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
    load_failures: Cell<usize>,
    record_failures_after_count: usize,
    history_failures: Cell<usize>,
    outcome_failures: Cell<usize>,
    ambiguous: Cell<Option<Write>>,
    reservations: RefCell<Vec<u32>>,
    stop_at: Option<Duration>,
    stop_at_wait: Option<usize>,
    stop_after_write: Cell<Option<Write>>,
    stopped: Cell<bool>,
    descriptions: Option<Cell<usize>>,
    unavailable_tool_calls: std::ops::Range<usize>,
    typing_fails: bool,
    post_fails: bool,
    count_failures: Cell<usize>,
    post_failures: Cell<usize>,
    post_attempts: RefCell<Vec<u32>>,
    stop_on_wait: bool,
    calls: RefCell<Vec<ToolCallId>>,
    replies: RefCell<Vec<(Conversation, MessageText)>>,
    waits: RefCell<Vec<Duration>>,
    events: RefCell<Vec<ChatEvent>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Write {
    Count,
    Turn,
    Outcome,
    Failure,
    Close,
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
                    provider_id: ProviderCallId::parse(&format!("p{i}")).unwrap(),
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
        fault(&self.load_failures)?;
        assert!(!self.closed.get());
        let turns = self.turns.borrow();
        let state = match (self.failed.get(), turns.last()) {
            (true, _) => ChatState::Replying(None),
            (_, Some(Turn::Answer { text, .. })) => ChatState::Replying(Some(text.clone())),
            _ => turns
                .iter()
                .enumerate()
                .find_map(|(turn, entry)| {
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
                })
                .map_or(
                    ChatState::AwaitingModel {
                        turns: turns.len() as u32,
                    },
                    ChatState::AwaitingTool,
                ),
        };
        Ok(ChatProgress {
            attempts: self.attempts.get(),
            state,
        })
    }

    fn history(&self, _: MessageId) -> Result<Vec<ChatMessage>, LedgerError> {
        fault(&self.history_failures)?;
        let mut history = vec![ChatMessage::Question(text("question"))];
        history.extend(self.turns.borrow().iter().cloned().map(ChatMessage::Turn));
        Ok(history)
    }

    fn count_attempt(&self, _: MessageId, previous: u32) -> Result<(), LedgerError> {
        fault(&self.count_failures)?;
        if self.attempts.get() == previous {
            self.attempts.set(previous + 1);
            self.reservations.borrow_mut().push(previous + 1);
        } else {
            assert_eq!(self.attempts.get(), previous + 1);
        }
        self.after_write(Write::Count)
    }

    fn record_turn(
        &self,
        _: MessageId,
        position: u32,
        turn: &ModelTurn,
    ) -> Result<(), LedgerError> {
        fault(&self.turn_failures)?;
        let mut turns = self.turns.borrow_mut();
        let recorded = match turn {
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
        };
        if let Some(existing) = turns.get(position as usize) {
            assert_eq!(existing, &recorded);
        } else {
            assert_eq!(position as usize, turns.len());
            turns.push(recorded);
            self.attempts.set(0);
        }
        self.after_write(Write::Turn)
    }

    fn record_outcome(
        &self,
        _: MessageId,
        turn: u32,
        call: u32,
        outcome: &ToolOutcome,
    ) -> Result<(), LedgerError> {
        fault(&self.outcome_failures)?;
        let mut turns = self.turns.borrow_mut();
        let Turn::Tools { calls, .. } = &mut turns[turn as usize] else {
            panic!("expected tools")
        };
        let mut recorded = calls.as_slice().to_vec();
        if let Some(existing) = recorded[call as usize].outcome.replace(outcome.clone()) {
            assert_eq!(&existing, outcome);
        } else {
            *calls = ToolCalls::new(recorded).unwrap();
            self.attempts.set(0);
        }
        self.after_write(Write::Outcome)
    }

    fn record_failure(&self, _: MessageId) -> Result<u32, LedgerError> {
        fault(&self.record_failures)?;
        if !self.failed.replace(true) {
            self.attempts.set(0);
            for turn in self.turns.borrow_mut().iter_mut() {
                if let Turn::Tools { calls, .. } = turn {
                    let mut recorded = calls.as_slice().to_vec();
                    for call in &mut recorded {
                        call.outcome
                            .get_or_insert_with(|| ToolOutcome::Failed(UNRECORDED_OUTCOME.into()));
                    }
                    *calls = ToolCalls::new(recorded).unwrap();
                }
            }
        }
        self.after_write(Write::Failure)?;
        Ok(self.attempts.get())
    }

    fn close(&self, _: MessageId) -> Result<(), LedgerError> {
        fault(&self.close_failures)?;
        self.closed.set(true);
        self.after_write(Write::Close)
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
        if let Some(reads) = &self.descriptions {
            assert_eq!(
                reads.replace(reads.get() + 1),
                0,
                "tool metadata read twice"
            );
        }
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
        if self
            .unavailable_tool_calls
            .contains(&self.calls.borrow().len())
        {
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
        self.post_attempts.borrow_mut().push(self.attempts.get());
        if fault(&self.post_failures).is_err() {
            Err(ChannelError::Status(503))
        } else if self.post_fails {
            Err(ChannelError::Status(404))
        } else {
            Ok(())
        }
    }
}

impl ChatRuntime for Peer {
    fn stopped(&self, wait: Duration) -> bool {
        if self.stopped.get() || wait.is_zero() {
            return self.stopped.get();
        }
        self.waits.borrow_mut().push(wait);
        self.stop_on_wait
            || self.stop_at == Some(wait)
            || self.stop_at_wait == Some(self.waits.borrow().len())
    }

    fn report(&self, event: ChatEvent) {
        self.events.borrow_mut().push(event);
    }
}

impl Peer {
    fn after_write(&self, write: Write) -> Result<(), LedgerError> {
        if self.stop_after_write.get() == Some(write) {
            self.stop_after_write.set(None);
            self.stopped.set(true);
        }
        if self.ambiguous.get() == Some(write) {
            self.ambiguous.set(None);
            if write == Write::Count {
                self.record_failures.set(self.record_failures_after_count);
            }
            Err(LedgerError::InUse)
        } else {
            Ok(())
        }
    }

    fn run(&self, models: impl IntoIterator<Item = Result<ModelTurn, ModelError>>) -> MessageId {
        self.run_with_tools(&[self], models)
    }

    fn run_with_tools(
        &self,
        tools: &[&dyn Tool],
        models: impl IntoIterator<Item = Result<ModelTurn, ModelError>>,
    ) -> MessageId {
        self.models.borrow_mut().extend(models);
        let conversation = conversation();
        let id = MessageId::derive(&conversation, &conversation.root);
        AnswerChat::new(self, self, self, tools, self)
            .unwrap()
            .run(&ClaimedMessage {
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

fn conversation() -> Conversation {
    Conversation {
        adapter: ChatAdapter::new("slack"),
        workspace: ChatId::parse("T1").unwrap(),
        channel: ChatId::parse("D1").unwrap(),
        root: MessageTs::parse("1.2").unwrap(),
    }
}

#[test]
fn duplicate_tool_registrations_are_rejected_by_name() {
    struct OtherTool;
    impl Tool for OtherTool {
        fn description(&self) -> &ToolDescription {
            static DESCRIPTION: ToolDescription = ToolDescription {
                name: "tool",
                description: "another test tool",
                schema: r#"{"type":"object"}"#,
            };
            &DESCRIPTION
        }

        fn run(&self, _: ToolCallId, _: &str) -> Result<ToolOutcome, ToolUnavailable> {
            panic!("registration must not run a tool");
        }
    }

    let peer = Peer::default();
    let tools: [&dyn Tool; 2] = [&peer, &OtherTool];
    let Err(error) = AnswerChat::new(&peer, &peer, &peer, &tools, &peer) else {
        panic!("duplicate tool registration was accepted");
    };
    assert_eq!(error.to_string(), "duplicate tool name: tool");
}

#[test]
fn tool_metadata_is_not_read_again_when_dispatching_a_call() {
    let peer = Peer {
        descriptions: Some(Cell::new(0)),
        models: RefCell::new(VecDeque::from([
            Ok(tools(&["tool"])),
            Ok(answer()),
            Ok(answer()),
        ])),
        ..Peer::default()
    };
    let tools: [&dyn Tool; 1] = [&peer];
    let chat = AnswerChat::new(&peer, &peer, &peer, &tools, &peer).unwrap();
    let conversation = conversation();
    let first = MessageId::derive(&conversation, &conversation.root);
    chat.run(&ClaimedMessage {
        id: first,
        conversation: conversation.clone(),
    });
    peer.assert_reply("answer");
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(first, 0, 0)]);
    assert_eq!(*peer.reservations.borrow(), [1; 4]);

    // Present the next question in the same Conversation with fresh progress.
    peer.closed.set(false);
    peer.attempts.set(0);
    peer.turns.borrow_mut().clear();
    peer.replies.borrow_mut().clear();
    chat.run(&ClaimedMessage {
        id: MessageId::derive(&conversation, &MessageTs::parse("1.3").unwrap()),
        conversation,
    });
    peer.assert_reply("answer");
    assert_eq!(peer.calls.borrow().len(), 1);
    assert_eq!(*peer.reservations.borrow(), [1; 6]);
    assert!(peer.models.borrow().is_empty());
}

#[test]
fn dispatches_to_the_named_tool_and_records_its_own_outcome() {
    struct NamedTool<'a> {
        description: ToolDescription,
        outcome: ToolOutcome,
        calls: &'a RefCell<Vec<(&'static str, ToolCallId, String)>>,
    }

    impl Tool for NamedTool<'_> {
        fn description(&self) -> &ToolDescription {
            &self.description
        }

        fn run(&self, id: ToolCallId, arguments: &str) -> Result<ToolOutcome, ToolUnavailable> {
            self.calls
                .borrow_mut()
                .push((self.description.name, id, arguments.into()));
            Ok(self.outcome.clone())
        }
    }

    let calls = RefCell::new(Vec::new());
    let make_tool = |name, outcome| NamedTool {
        description: ToolDescription {
            name,
            description: "fixture",
            schema: "{}",
        },
        outcome,
        calls: &calls,
    };
    let first = make_tool("first", ToolOutcome::Succeeded("first result".into()));
    let second = make_tool("second", ToolOutcome::Failed("second result".into()));
    let peer = Peer {
        models: RefCell::new(VecDeque::from([
            Ok(tools(&["second", "first"])),
            Ok(answer()),
        ])),
        ..Peer::default()
    };
    let conversation = conversation();
    let id = MessageId::derive(&conversation, &conversation.root);
    AnswerChat::new(&peer, &peer, &peer, &[&first, &second], &peer)
        .unwrap()
        .run(&ClaimedMessage { id, conversation });

    assert_eq!(
        *calls.borrow(),
        [
            (
                "second",
                ToolCallId::derive(id, 0, 0),
                r#"{"index":0}"#.into()
            ),
            (
                "first",
                ToolCallId::derive(id, 0, 1),
                r#"{"index":1}"#.into()
            ),
        ]
    );
    let seen = peer.seen.borrow();
    let ChatMessage::Turn(Turn::Tools { calls, .. }) = &seen[1][1] else {
        panic!("expected tool outcomes in the next model request")
    };
    assert_eq!(calls.as_slice()[0].outcome.as_ref(), Some(&second.outcome));
    assert_eq!(calls.as_slice()[1].outcome.as_ref(), Some(&first.outcome));
    peer.assert_reply("answer");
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
fn reusing_a_provider_call_id_in_a_later_turn_gets_a_distinct_stable_identity() {
    let peer = Peer {
        unavailable_tool_calls: 2..3,
        ..Peer::default()
    };
    let id = peer.run([Ok(tools(&["tool"])), Ok(tools(&["tool"])), Ok(answer())]);
    assert_eq!(
        *peer.calls.borrow(),
        [
            ToolCallId::derive(id, 0, 0),
            ToolCallId::derive(id, 1, 0),
            ToolCallId::derive(id, 1, 0),
        ]
    );
    peer.assert_reply("answer");
}

#[test]
fn unavailable_tool_retries_the_same_identity_four_times_then_apologizes() {
    let peer = Peer {
        unavailable_tool_calls: 1..usize::MAX,
        ..Peer::default()
    };
    let id = peer.run([Ok(tools(&["tool"]))]);
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0); 4]);
    assert_eq!(peer.waits(), [1, 3, 9]);
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn resumed_tool_call_respects_the_remaining_attempt_budget() {
    for (used, tool) in [(3, "tool"), (4, "tool"), (4, "unregistered")] {
        let peer = Peer {
            unavailable_tool_calls: 1..usize::MAX,
            // Expose an erroneous outcome write before it can request another model turn.
            stop_after_write: Cell::new(Some(Write::Outcome)),
            ..Peer::default()
        };
        let conversation = conversation();
        let id = MessageId::derive(&conversation, &conversation.root);
        peer.record_turn(id, 0, &tools(&[tool])).unwrap();
        peer.attempts.set(used);

        peer.run([]);
        let turns = peer.turns.borrow();
        let [
            Turn::Tools {
                calls: recorded, ..
            },
        ] = turns.as_slice()
        else {
            panic!("expected the resumed tool turn");
        };
        assert!(
            matches!(&recorded.as_slice()[0].outcome,
                Some(ToolOutcome::Failed(body)) if body == UNRECORDED_OUTCOME),
            "exhausted call to {tool} must keep the unrecorded-outcome notice"
        );
        let calls = peer.calls.borrow();
        let reservations = peer.reservations.borrow();
        if used == 3 {
            assert_eq!(*calls, [ToolCallId::derive(id, 0, 0)]);
            assert_eq!(*reservations, [4, 1]);
        } else {
            assert!(calls.is_empty());
            assert_eq!(*reservations, [1]);
        }
        assert!(peer.seen.borrow().is_empty());
        assert_eq!(*peer.post_attempts.borrow(), [1]);
        peer.assert_reply(FAILURE_REPLY);
    }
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
    for error in [
        ModelError::Authentication,
        ModelError::Rejected { status: 400 },
        ModelError::InvalidHistory("test"),
        ModelError::InvalidTool,
        ModelError::InvalidResponse,
        ModelError::Truncated,
        ModelError::Refused,
    ] {
        let peer = Peer::default();
        peer.run([Err(error)]);
        assert_eq!(peer.seen.borrow().len(), 1, "{error:?}");
        assert!(peer.waits().is_empty(), "{error:?}");
        let replies = peer.replies.borrow();
        assert_eq!(replies.len(), 1, "{error:?}");
        assert_eq!(replies[0].1.as_str(), FAILURE_REPLY, "{error:?}");
        assert!(peer.closed.get(), "{error:?}");
    }
}

#[test]
fn eight_tool_turns_or_exhausted_durable_attempts_end_the_loop() {
    let peer = Peer::default();
    let id = peer.run(
        (0..7)
            .map(|_| Ok(tools(&["unknown"])))
            .chain([Ok(tools(&["tool"]))]),
    );
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 7, 0)]);
    let turns = peer.turns.borrow();
    let Turn::Tools { calls, .. } = &turns[7] else {
        panic!("expected tool turn");
    };
    assert_eq!(
        calls.as_slice()[0].outcome,
        Some(ToolOutcome::Failed("business failure".into()))
    );
    assert_eq!(peer.seen.borrow().len(), 8);
    peer.assert_reply(FAILURE_REPLY);

    let resumed = Peer {
        attempts: Cell::new(3),
        ..Peer::default()
    };
    resumed.run([Err(ModelError::Timeout)]);
    assert_eq!(resumed.seen.borrow().len(), 1);
    assert_eq!(*resumed.reservations.borrow(), [4, 1]);
    assert_eq!(*resumed.post_attempts.borrow(), [1]);
    resumed.assert_reply(FAILURE_REPLY);

    let exhausted = Peer {
        attempts: Cell::new(4),
        ..Peer::default()
    };
    exhausted.run([]);
    assert!(exhausted.seen.borrow().is_empty());
    assert_eq!(*exhausted.reservations.borrow(), [1]);
    exhausted.assert_reply(FAILURE_REPLY);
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
fn an_unrecordable_failure_waits_for_storage_then_posts_a_counted_apology() {
    let peer = Peer {
        attempts: Cell::new(4),
        record_failures: Cell::new(5),
        close_failures: Cell::new(4),
        ..Peer::default()
    };
    peer.run([]);
    assert_eq!(*peer.post_attempts.borrow(), [1]);
    assert_eq!(peer.waits(), [1, 3, 9, 30, 30, 1, 3, 9, 30]);
    assert!(peer.failed.get());
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn shutdown_and_restart_during_unrecordable_failure_never_post() {
    for stop_at in [1, 3, 9, 30] {
        let peer = Peer {
            attempts: Cell::new(4),
            record_failures: Cell::new(8),
            stop_at: Some(Duration::from_secs(stop_at)),
            ..Peer::default()
        };
        for _ in 0..2 {
            peer.run([]);
            assert!(peer.replies.borrow().is_empty(), "shutdown at {stop_at}s");
            assert!(!peer.failed.get());
            assert!(!peer.closed.get());
            assert_eq!(peer.attempts.get(), 4);
        }
    }
}

#[test]
fn terminal_post_failure_closes_and_never_switches_to_an_apology() {
    for (failed, want) in [(false, "answer"), (true, FAILURE_REPLY)] {
        let peer = Peer {
            turns: RefCell::new(if failed {
                vec![]
            } else {
                vec![Turn::Answer {
                    text: text("answer"),
                    continuation: None,
                }]
            }),
            failed: Cell::new(failed),
            post_fails: true,
            close_failures: Cell::new(4),
            ..Peer::default()
        };
        peer.run([]);
        assert_eq!(peer.waits(), [1, 3, 9, 30]);
        peer.assert_reply(want);
        let events = peer.events.borrow();
        let finished: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, ChatEvent::ReplyPosted | ChatEvent::Terminal(_)))
            .collect();
        assert!(
            matches!(
                finished.as_slice(),
                [
                    ChatEvent::Terminal(ChatFailure::Post(ChannelError::Status(404))),
                    ChatEvent::Terminal(ChatFailure::Store(_))
                ]
            ),
            "{want}: {events:?}"
        );
    }
}

#[test]
fn uncertain_checkpoints_retry_only_the_write() {
    for fault in [
        Write::Count,
        Write::Turn,
        Write::Outcome,
        Write::Failure,
        Write::Close,
    ] {
        let peer = Peer {
            ambiguous: Cell::new(Some(fault)),
            ..Peer::default()
        };
        let last = if fault == Write::Failure {
            Err(ModelError::Refused)
        } else {
            Ok(answer())
        };
        let id = peer.run([Ok(tools(&["tool"])), last]);
        peer.assert_reply(if fault == Write::Failure {
            FAILURE_REPLY
        } else {
            "answer"
        });
        assert_eq!(peer.seen.borrow().len(), 2);
        assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0)]);
        assert_eq!(*peer.reservations.borrow(), [1, 1, 1, 1]);
        assert_eq!(peer.waits(), [1]);
        assert_eq!(peer.ambiguous.get(), None);
    }
}

#[test]
fn retryable_store_errors_before_model_or_after_tool_do_not_replay_effects() {
    let peer = Peer {
        load_failures: Cell::new(1),
        history_failures: Cell::new(1),
        count_failures: Cell::new(1),
        outcome_failures: Cell::new(1),
        ..Peer::default()
    };
    peer.run([Ok(tools(&["tool"])), Ok(answer())]);
    peer.assert_reply("answer");
    assert_eq!(peer.seen.borrow().len(), 2);
    assert_eq!(peer.calls.borrow().len(), 1);
    assert_eq!(*peer.reservations.borrow(), [1, 1, 1, 1]);
    assert_eq!(peer.waits(), [1, 1, 1, 1]);
}

#[test]
fn exhausted_tool_outcome_writes_end_the_message_without_replaying_the_tool() {
    let peer = Peer {
        outcome_failures: Cell::new(4),
        ..Peer::default()
    };
    let id = peer.run([Ok(tools(&["tool", "tool"]))]);
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0)]);
    assert_eq!(peer.waits(), [1, 3, 9]);
    assert_eq!(peer.seen.borrow().len(), 1);
    let turns = peer.turns.borrow();
    let [Turn::Tools { calls, .. }] = turns.as_slice() else {
        panic!("expected one tool turn")
    };
    let [first, second] = calls.as_slice() else {
        panic!("expected two recorded calls")
    };
    let unrecorded = Some(ToolOutcome::Failed(UNRECORDED_OUTCOME.into()));
    assert_eq!(first.outcome, unrecorded);
    assert_eq!(second.outcome, unrecorded);
    let events = peer.events.borrow();
    let terminal: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, ChatEvent::Terminal(_)))
        .collect();
    assert!(
        matches!(
            terminal.as_slice(),
            [ChatEvent::Terminal(ChatFailure::Store(_))]
        ),
        "{events:?}"
    );
    peer.assert_reply(FAILURE_REPLY);
    assert_eq!(*peer.post_attempts.borrow(), [1]);
    assert_eq!(*peer.reservations.borrow(), [1, 1, 1]);
}

#[test]
fn shutdown_during_store_backoff_or_repair_leaves_the_message_open() {
    let turn = Peer {
        turn_failures: Cell::new(1),
        stop_at: Some(Duration::from_secs(1)),
        ..Peer::default()
    };
    turn.run([Ok(answer())]);
    assert_eq!(turn.seen.borrow().len(), 1);
    assert!(turn.replies.borrow().is_empty());
    assert!(!turn.closed.get());

    let close = Peer {
        close_failures: Cell::new(4),
        stop_at: Some(STORE_RECOVERY),
        ..Peer::default()
    };
    close.run([Ok(tools(&["tool"])), Ok(answer())]);
    assert_eq!(close.seen.borrow().len(), 2);
    assert_eq!(close.calls.borrow().len(), 1);
    assert_eq!(close.replies.borrow().len(), 1);
    assert_eq!(close.waits(), [1, 3, 9, 30]);
    assert!(!close.closed.get());

    let apology = Peer {
        failed: Cell::new(true),
        attempts: Cell::new(3),
        count_failures: Cell::new(4),
        stop_at: Some(STORE_RECOVERY),
        ..Peer::default()
    };
    apology.run([]);
    assert!(apology.replies.borrow().is_empty());
    assert_eq!(apology.attempts.get(), 3);
    assert!(!apology.closed.get());
}

#[test]
fn recorded_apology_waits_for_a_durable_reservation() {
    for resumed in [false, true] {
        let peer = Peer {
            failed: Cell::new(resumed),
            attempts: Cell::new(if resumed { 3 } else { 4 }),
            count_failures: Cell::new(8),
            ..Peer::default()
        };
        peer.run([]);
        assert_eq!(
            peer.waits(),
            if resumed {
                &([9, 1, 3, 9, 30, 9, 1, 3, 9, 30, 9])[..]
            } else {
                &([1, 3, 9, 30, 1, 3, 9, 30])[..]
            }
        );
        assert_eq!(*peer.post_attempts.borrow(), [if resumed { 4 } else { 1 }]);
        peer.assert_reply(FAILURE_REPLY);
    }
}

#[test]
fn recorded_failure_with_unreadable_progress_never_posts_uncounted() {
    for (used, posts) in [(4, &[][..]), (3, &[4][..])] {
        let peer = Peer {
            failed: Cell::new(true),
            attempts: Cell::new(used),
            load_failures: Cell::new(4),
            record_failures: Cell::new(4),
            ..Peer::default()
        };
        peer.run([]);
        assert_eq!(*peer.post_attempts.borrow(), posts, "attempts used: {used}");
        assert_eq!(*peer.reservations.borrow(), posts);
        assert_eq!(peer.record_failures.get(), 0);
        assert!(peer.closed.get());
        assert!(
            peer.replies
                .borrow()
                .iter()
                .all(|(_, reply)| reply.as_str() == FAILURE_REPLY)
        );
    }
}

#[test]
fn recorded_apology_reloads_a_reservation_that_applied_but_errored() {
    for (record_failures, stop_at_wait, waits, closed) in [
        (0, None, &([9, 1, 3, 9, 30])[..], true),
        (4, None, &[9, 1, 3, 9, 30, 30, 30, 30, 30], true),
        (4, Some(6), &[9, 1, 3, 9, 30, 30], false),
    ] {
        let peer = Peer {
            failed: Cell::new(true),
            attempts: Cell::new(3),
            count_failures: Cell::new(3),
            ambiguous: Cell::new(Some(Write::Count)),
            record_failures_after_count: record_failures,
            stop_at_wait,
            ..Peer::default()
        };
        peer.run([]);
        assert_eq!(*peer.reservations.borrow(), [4]);
        assert!(peer.replies.borrow().is_empty());
        assert_eq!(peer.closed.get(), closed);
        assert_eq!(peer.waits(), waits);
    }
}

#[test]
fn decided_replies_respect_the_durable_post_budget() {
    for (failed, want) in [(false, "answer"), (true, FAILURE_REPLY)] {
        for (used, failures, counts, waits) in [
            (0, 1, &([1, 2])[..], &([1])[..]),
            (0, 4, &[1, 2, 3, 4], &[1, 3, 9]),
            (3, 0, &[4], &[9]),
            (4, 0, &[], &[]),
        ] {
            let peer = Peer {
                turns: RefCell::new(if failed {
                    vec![]
                } else {
                    vec![Turn::Answer {
                        text: text("answer"),
                        continuation: None,
                    }]
                }),
                failed: Cell::new(failed),
                attempts: Cell::new(used),
                post_failures: Cell::new(failures),
                ..Peer::default()
            };
            peer.run([]);
            assert!(peer.closed.get());
            assert_eq!(*peer.post_attempts.borrow(), counts);
            assert_eq!(peer.waits(), waits);
            let events = peer.events.borrow();
            let finished: Vec<_> = events
                .iter()
                .filter(|event| matches!(event, ChatEvent::ReplyPosted | ChatEvent::Terminal(_)))
                .collect();
            assert!(
                matches!(
                    (used, failures, finished.as_slice()),
                    (4, _, [ChatEvent::Terminal(ChatFailure::Attempts)])
                        | (
                            _,
                            4,
                            [ChatEvent::Terminal(ChatFailure::Post(
                                ChannelError::Status(503)
                            ))]
                        )
                        | (0 | 3, 0 | 1, [ChatEvent::ReplyPosted])
                ),
                "{want}, attempts already used: {used}, failures: {failures}, events: {events:?}"
            );
            assert!(
                peer.replies
                    .borrow()
                    .iter()
                    .all(|(_, reply)| reply.as_str() == want)
            );
        }
    }
}

#[test]
fn exhausted_answer_reservation_posts_only_a_counted_apology() {
    for (used, waits) in [(0, &[1, 3, 9][..]), (3, &[9, 1, 3, 9][..])] {
        let peer = Peer {
            turns: RefCell::new(vec![Turn::Answer {
                text: text("answer"),
                continuation: None,
            }]),
            attempts: Cell::new(used),
            count_failures: Cell::new(4),
            ..Peer::default()
        };
        peer.run([]);
        assert!(peer.seen.borrow().is_empty());
        let events = peer.events.borrow();
        let finished: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, ChatEvent::Terminal(_) | ChatEvent::ReplyPosted))
            .collect();
        assert!(
            matches!(
                finished.as_slice(),
                [
                    ChatEvent::Terminal(ChatFailure::Store(_)),
                    ChatEvent::ReplyPosted
                ]
            ),
            "{events:?}"
        );
        assert_eq!(*peer.reservations.borrow(), [1]);
        assert_eq!(*peer.post_attempts.borrow(), [1]);
        assert_eq!(peer.waits(), waits);
        assert!(peer.failed.get());
        peer.assert_reply(FAILURE_REPLY);
    }
}

#[test]
fn shutdown_after_a_tool_turn_defers_dispatch_without_regenerating_the_turn() {
    let peer = Peer {
        stop_after_write: Cell::new(Some(Write::Turn)),
        ..Peer::default()
    };
    let id = peer.run([Ok(tools(&["tool"]))]);
    assert!(peer.calls.borrow().is_empty());
    assert_eq!(*peer.reservations.borrow(), [1]);
    assert!(peer.replies.borrow().is_empty());
    assert!(!peer.closed.get());

    peer.stopped.set(false);
    peer.run([Ok(answer())]);
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0)]);
    assert_eq!(peer.seen.borrow().len(), 2);
    peer.assert_reply("answer");
}

#[test]
fn shutdown_leaves_an_unregistered_call_pending_until_resume() {
    let peer = Peer {
        stop_after_write: Cell::new(Some(Write::Turn)),
        ..Peer::default()
    };
    let assert_pending = |phase: &str| {
        let turns = peer.turns.borrow();
        let [Turn::Tools { calls, .. }] = turns.as_slice() else {
            panic!("expected one recorded tool turn {phase}");
        };
        assert_eq!(calls.as_slice()[0].outcome, None, "{phase}");
        assert!(peer.calls.borrow().is_empty(), "{phase}");
        assert!(peer.replies.borrow().is_empty(), "{phase}");
        assert!(!peer.closed.get(), "{phase}");
    };

    let id = peer.run_with_tools(&[], [Ok(tools(&["tool"]))]);
    assert_pending("after recording the turn");
    peer.run_with_tools(&[], []);
    assert_pending("on stopped re-entry");

    peer.stopped.set(false);
    peer.run([Ok(answer())]);
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0)]);
    assert_eq!(peer.seen.borrow().len(), 2);
    peer.assert_reply("answer");
}

#[test]
fn shutdown_after_an_outcome_defers_the_model_without_repeating_the_call() {
    let peer = Peer {
        stop_after_write: Cell::new(Some(Write::Outcome)),
        ..Peer::default()
    };
    let id = peer.run([Ok(tools(&["tool"]))]);
    assert_eq!(peer.seen.borrow().len(), 1);
    assert_eq!(*peer.reservations.borrow(), [1; 2]);
    assert!(peer.replies.borrow().is_empty());
    assert!(!peer.closed.get());

    peer.stopped.set(false);
    peer.run([Ok(answer())]);
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0)]);
    let seen = peer.seen.borrow();
    assert_eq!(seen.len(), 2);
    let Some(ChatMessage::Turn(Turn::Tools { calls, .. })) = seen[1].last() else {
        panic!("expected the recorded tool turn");
    };
    assert_eq!(
        calls.as_slice()[0].outcome,
        Some(ToolOutcome::Failed("business failure".into()))
    );
    peer.assert_reply("answer");
}

#[test]
fn shutdown_after_an_answer_defers_posting_without_requesting_the_model_again() {
    let peer = Peer {
        stop_after_write: Cell::new(Some(Write::Turn)),
        ..Peer::default()
    };
    peer.run([Ok(answer())]);
    assert!(peer.replies.borrow().is_empty());
    assert_eq!(*peer.reservations.borrow(), [1]);
    assert!(!peer.closed.get());

    peer.stopped.set(false);
    peer.run([]);
    assert_eq!(peer.seen.borrow().len(), 1);
    peer.assert_reply("answer");
}

#[test]
fn shutdown_after_a_failure_defers_the_counted_apology_until_resume() {
    let peer = Peer {
        stop_after_write: Cell::new(Some(Write::Failure)),
        ..Peer::default()
    };
    peer.run([Err(ModelError::Refused)]);
    assert!(
        peer.post_attempts.borrow().is_empty(),
        "post during shutdown"
    );
    assert!(peer.failed.get());
    assert!(!peer.closed.get());
    assert_eq!(peer.seen.borrow().len(), 1);
    assert_eq!(*peer.reservations.borrow(), [1]);
    assert!(peer.replies.borrow().is_empty());

    peer.stopped.set(false);
    peer.run([]);
    assert_eq!(peer.seen.borrow().len(), 1);
    assert_eq!(*peer.reservations.borrow(), [1, 1]);
    assert_eq!(*peer.post_attempts.borrow(), [1]);
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn shutdown_during_backoff_leaves_the_message_open() {
    let peer = Peer {
        turns: RefCell::new(vec![Turn::Answer {
            text: text("answer"),
            continuation: None,
        }]),
        post_failures: Cell::new(1),
        stop_at_wait: Some(1),
        ..Peer::default()
    };
    peer.run([]);
    assert_eq!(peer.waits(), [1]);
    assert_eq!(*peer.post_attempts.borrow(), [1]);
    assert_eq!(peer.attempts.get(), 1);
    assert!(!peer.closed.get());

    peer.run([]);
    assert_eq!(*peer.post_attempts.borrow(), [1, 2]);
    assert!(
        peer.replies
            .borrow()
            .iter()
            .all(|(_, text)| text.as_str() == "answer")
    );
    assert!(peer.closed.get());
    assert!(peer.seen.borrow().is_empty());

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
    for outcome in [
        ToolOutcome::Succeeded(sensitive.into()),
        ToolOutcome::Failed(sensitive.into()),
    ] {
        let turn = Turn::Tools {
            text: Some(text(sensitive)),
            continuation: Some(Continuation {
                format: sensitive.into(),
                data: sensitive.into(),
            }),
            calls: ToolCalls::new(vec![RecordedCall {
                call: ToolCall {
                    provider_id: ProviderCallId::parse(sensitive).unwrap(),
                    name: sensitive.into(),
                    arguments: sensitive.into(),
                },
                outcome: Some(outcome),
            }])
            .unwrap(),
        };
        assert!(!format!("{turn:?}").contains(sensitive));
    }
}
