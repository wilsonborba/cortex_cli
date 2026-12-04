use cortex_cli::domain::{
    models::chat::{ChatFailure, ChatPage, ChatSummary, StreamEvent},
    services::chat::{ChatApi, ChatState, follow_transport},
};
use serde_json::{Value, json};
use std::io::{Cursor, Read};

const CHAT: &str = "10000000-0000-4000-8000-000000000001";
const OUTPUT: &str = "20000000-0000-4000-8000-000000000002";
const A: &str = "30000000-0000-4000-8000-000000000003";
const B: &str = "40000000-0000-4000-8000-000000000004";

fn event(id: Option<u64>, name: &str, data: Value) -> StreamEvent {
    StreamEvent::from_payload(
        id,
        name.into(),
        json!({"message":"fixture","data":data})
            .to_string()
            .as_bytes(),
    )
    .unwrap()
}
fn call(id: u64, call: &str) -> StreamEvent {
    event(
        Some(id),
        "tool_call",
        json!({"call_id":call,"name":"view_file","arguments":{"path":"Cargo.toml"}}),
    )
}
fn accepted(id: u64, call: &str) -> StreamEvent {
    event(
        Some(id),
        "tool_result_accepted",
        json!({"protocol_version":1,"session_id":CHAT,"output_id":OUTPUT,"call_id":call,"name":"view_file"}),
    )
}
fn state() -> ChatState {
    ChatState {
        chat_id: Some(CHAT.into()),
        output_id: Some(OUTPUT.into()),
        ..Default::default()
    }
}

#[test]
fn accepted_result_closes_only_matching_call_before_the_successor() {
    let mut state = state();
    state.apply(&call(1, A)).unwrap();
    assert_eq!(state.tool_request.take().unwrap().call_id, A);
    // Consuming an actionable request is not server acceptance of its result.
    assert!(state.apply(&call(2, B)).is_err());
    assert_eq!(state.last_event, 1);
    assert!(state.apply(&accepted(2, B)).is_err());
    assert_eq!(state.active_tool.as_ref().unwrap().call_id, A);
    state.apply(&accepted(2, A)).unwrap();
    state.apply(&call(3, B)).unwrap();
    assert_eq!(state.tool_request.take().unwrap().call_id, B);
    state.apply(&accepted(4, B)).unwrap();
    assert!(state.active_tool.is_none());
    // A replay with a new cursor cannot run an already observed call again.
    assert!(!state.apply(&call(5, A)).unwrap());
    assert!(state.tool_request.is_none());
    assert_eq!(state.last_event, 5);
}

#[test]
fn cold_replay_reduces_historical_tools_before_exposing_only_live_pending_call() {
    let mut state = state();
    state
        .apply(&event(
            None,
            "replay_boundary",
            json!({"protocol_version":1,"session_id":CHAT,"output_id":OUTPUT,"replay_through":4}),
        ))
        .unwrap();
    let mut dispatched = Vec::new();
    for event in [
        call(1, A),
        accepted(2, A),
        call(3, B),
        event(Some(4), "notice", json!({"notice_number":1201})),
    ] {
        state.apply(&event).unwrap();
        if state.replay_through.is_none()
            && let Some(request) = state.tool_request.take()
        {
            dispatched.push(request.call_id);
        }
    }
    assert_eq!(dispatched, [B]);
    assert_eq!(state.active_tool.as_ref().unwrap().call_id, B);
}

#[test]
fn cold_restore_cannot_execute_a_call_without_the_boundary() {
    let mut state = state();
    state.awaiting_replay_boundary = true;
    assert!(state.apply(&call(1, A)).is_err());
    assert!(state.tool_request.is_none());
    assert!(state.seen_tool_calls.is_empty());
    assert_eq!(state.last_event, 0);
}

#[test]
fn verified_fresh_child_attachment_reduces_history_before_exposing_virgin_pending_work() {
    let mut state = state();
    state.awaiting_replay_boundary = true;
    state.replay_effects_owned = true;
    state
        .apply(&event(
            None,
            "replay_boundary",
            json!({"protocol_version":1,"session_id":CHAT,"output_id":OUTPUT,"replay_through":3}),
        ))
        .unwrap();
    state.apply(&call(1, A)).unwrap();
    state.apply(&accepted(2, A)).unwrap();
    let command = event(
        Some(3),
        "tool_call",
        json!({"call_id":B,"name":"run_command","arguments":{"cwd":".","argv":["printf","child"]}}),
    );
    state.apply(&command).unwrap();
    assert!(state.replay_through.is_none());
    assert!(state.replayed_tool_calls.is_empty());
    assert_eq!(state.tool_request.as_ref().unwrap().call_id, B);
    assert_eq!(state.accepted_tool_calls[0].0, A);
}

#[test]
fn duplicate_at_high_water_releases_the_pending_replayed_call() {
    let mut state = state();
    state.awaiting_replay_boundary = true;
    state
        .apply(&event(
            None,
            "replay_boundary",
            json!({"protocol_version":1,"session_id":CHAT,"output_id":OUTPUT,"replay_through":2}),
        ))
        .unwrap();
    state.apply(&call(1, A)).unwrap();
    assert_eq!(state.replay_through, Some(2));
    assert!(state.apply(&call(2, A)).unwrap());
    assert!(state.replay_through.is_none());
    assert_eq!(state.tool_request.take().unwrap().call_id, A);
}

#[test]
fn same_call_with_changed_arguments_is_not_a_replay() {
    let mut state = state();
    state.apply(&call(1, A)).unwrap();
    let mut changed = call(2, A);
    changed.data["arguments"]["path"] = json!("different.txt");
    assert!(state.apply(&changed).is_err());
    assert_eq!(
        state.tool_request.as_ref().unwrap().arguments["path"],
        "Cargo.toml"
    );
}

#[test]
fn repeated_acceptance_cannot_clear_a_different_pending_call() {
    let mut state = state();
    state.apply(&call(1, A)).unwrap();
    state.tool_request.take();
    state.apply(&accepted(2, A)).unwrap();
    state.apply(&call(3, B)).unwrap();
    assert!(!state.apply(&accepted(4, A)).unwrap());
    assert_eq!(state.active_tool.as_ref().unwrap().call_id, B);
    assert_eq!(state.tool_request.as_ref().unwrap().call_id, B);
}

struct NoReconnect;
impl ChatApi for NoReconnect {
    fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
        panic!("no prompt retry")
    }
    fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
        panic!("no selection")
    }
    fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
        panic!("no selection")
    }
    fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
        panic!("stream is complete")
    }
    fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
        panic!("no cancellation")
    }
}

#[test]
fn worker_validates_and_forwards_without_a_second_actionable_state() {
    let events = [
        call(1, A),
        accepted(2, A),
        call(3, B),
        accepted(4, B),
        event(
            Some(5),
            "done",
            json!({"session_id":CHAT,"output_id":OUTPUT,"total_ms":1}),
        ),
    ];
    let source = events
        .iter()
        .map(|e| {
            format!(
                "id: {}\nevent: {}\ndata: {}\n\n",
                e.id.unwrap(),
                e.name,
                json!({"message":e.message,"data":e.data})
            )
        })
        .collect::<String>();
    let mut transport = state();
    let mut ui = state();
    let mut submitted = Vec::new();
    follow_transport(
        &NoReconnect,
        Box::new(Cursor::new(source.into_bytes())),
        &mut transport,
        |event| {
            ui.apply(&event)?;
            if let Some(request) = ui.tool_request.take() {
                submitted.push(request.call_id);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(submitted, [A, B]);
    assert!(transport.complete && ui.complete);
    assert!(transport.active_tool.is_none());
    assert!(transport.seen_tool_calls.is_empty());
}

#[test]
fn successor_streams_while_the_previous_result_http_response_is_still_pending() {
    use cortex_cli::domain::models::tools::{ToolName, ToolResult};
    use std::{
        sync::{Arc, Mutex, mpsc},
        thread,
        time::Duration,
    };
    struct Api {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        results: Mutex<Vec<String>>,
    }
    impl ChatApi for Api {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("no prompt retry")
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            panic!("no selection")
        }
        fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
            panic!("no selection")
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("complete fixture")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("no cancellation")
        }
        fn submit_tool_result(
            &self,
            _: &str,
            _: &str,
            result: &ToolResult,
        ) -> Result<(), ChatFailure> {
            self.results.lock().unwrap().push(result.call_id.clone());
            if result.call_id == A {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            Ok(())
        }
    }
    struct Stream {
        frames: mpsc::Receiver<Vec<u8>>,
        current: Cursor<Vec<u8>>,
    }
    impl Read for Stream {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            loop {
                let n = self.current.read(out)?;
                if n > 0 {
                    return Ok(n);
                }
                self.current =
                    Cursor::new(self.frames.recv_timeout(Duration::from_secs(10)).map_err(
                        |_| {
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "fixture coordination failed",
                            )
                        },
                    )?);
            }
        }
    }
    fn frame(e: StreamEvent) -> Vec<u8> {
        format!(
            "id: {}\nevent: {}\ndata: {}\n\n",
            e.id.unwrap(),
            e.name,
            json!({"message":e.message,"data":e.data})
        )
        .into_bytes()
    }
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let api = Arc::new(Api {
        entered: entered_tx,
        release: Mutex::new(release_rx),
        results: Mutex::new(Vec::new()),
    });
    let (frames_tx, frames_rx) = mpsc::channel();
    let (events_tx, events_rx) = mpsc::channel();
    let transport_api = api.clone();
    let transport = thread::spawn(move || {
        let mut state = state();
        follow_transport(
            transport_api.as_ref(),
            Box::new(Stream {
                frames: frames_rx,
                current: Cursor::new(Vec::new()),
            }),
            &mut state,
            |event| events_tx.send(event).map_err(|_| ChatFailure::Connection),
        )
        .unwrap();
        assert!(state.seen_tool_calls.is_empty());
    });
    let mut ui = state();
    frames_tx.send(frame(call(1, A))).unwrap();
    ui.apply(&events_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .unwrap();
    assert_eq!(ui.tool_request.take().unwrap().call_id, A);
    let post_api = api.clone();
    let post = thread::spawn(move || {
        post_api
            .submit_tool_result(
                CHAT,
                OUTPUT,
                &ToolResult {
                    call_id: A.into(),
                    name: ToolName::ViewFile,
                    output: "fixture A".into(),
                },
            )
            .unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // The server journal has accepted A, but its HTTP response is deliberately
    // held. The next model call can already deliver marker A and request B.
    frames_tx.send(frame(accepted(2, A))).unwrap();
    frames_tx.send(frame(call(3, B))).unwrap();
    let accepted_a = events_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let next = events_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(next.name, "tool_call");
    assert!(!post.is_finished());
    release_tx.send(()).unwrap();
    post.join().unwrap();
    ui.apply(&accepted_a).unwrap();
    ui.apply(&next).unwrap();
    assert_eq!(ui.tool_request.take().unwrap().call_id, B);
    api.submit_tool_result(
        CHAT,
        OUTPUT,
        &ToolResult {
            call_id: B.into(),
            name: ToolName::ViewFile,
            output: "fixture B".into(),
        },
    )
    .unwrap();
    frames_tx.send(frame(accepted(4, B))).unwrap();
    frames_tx
        .send(frame(event(
            Some(5),
            "done",
            json!({"session_id":CHAT,"output_id":OUTPUT,"total_ms":1}),
        )))
        .unwrap();
    for _ in 0..2 {
        ui.apply(&events_rx.recv_timeout(Duration::from_secs(10)).unwrap())
            .unwrap();
    }
    transport.join().unwrap();
    assert!(ui.complete);
    assert_eq!(*api.results.lock().unwrap(), [A, B]);
}
