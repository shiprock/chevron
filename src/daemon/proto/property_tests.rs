use super::{
    CmdEndEvent, CmdStartEvent, DaemonVersion, EventPayload, ProtoError, Request, Response,
    SubscribeSpec, decode_request, decode_response, encode_request, encode_response,
    percent_decode, read_frame,
};
use crate::segments::git::{OpState, RepoStatus};
use proptest::prelude::*;
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::time::Duration;

/// Any Unicode text, weighted towards characters the wire format treats specially.
/// `any::<String>()` would leave out control characters.
fn text(min: usize) -> impl Strategy<Value = String> {
    let special = prop::sample::select(vec![
        '%', ' ', '=', '\n', '\r', '\t', '\0', '\x7f', '\u{85}', '\u{a0}', '\u{2028}',
    ]);
    prop::collection::vec(prop_oneof![special, any::<char>()], min..24)
        .prop_map(|chars| chars.into_iter().collect())
}

fn path(min: usize) -> impl Strategy<Value = PathBuf> {
    text(min).prop_map(PathBuf::from)
}

fn status() -> impl Strategy<Value = RepoStatus> {
    let state = prop::option::of(prop::sample::select(vec![
        OpState::Rebasing,
        OpState::Merging,
        OpState::CherryPick,
        OpState::Bisect,
    ]));
    (text(0), text(0), any::<bool>(), state, any::<[u32; 7]>()).prop_map(
        |(repo_name, branch, detached, state, counts)| {
            let [
                staged,
                modified,
                untracked,
                conflicted,
                ahead,
                behind,
                stashed,
            ] = counts;
            RepoStatus {
                repo_name,
                branch,
                detached,
                state,
                staged,
                modified,
                untracked,
                conflicted,
                ahead,
                behind,
                stashed,
            }
        },
    )
}

fn cmd_start() -> impl Strategy<Value = Request> {
    (text(0), text(0), text(0), path(0), text(0), any::<i64>()).prop_map(
        |(id, session_id, hostname, cwd, cmd, started_at_ms)| {
            Request::CmdStart(CmdStartEvent {
                id,
                session_id,
                hostname,
                cwd,
                cmd,
                started_at_ms,
            })
        },
    )
}

fn cmd_end() -> impl Strategy<Value = Request> {
    (
        text(0),
        any::<i64>(),
        any::<u64>(),
        any::<i32>(),
        any::<Option<i64>>(),
        any::<Option<bool>>(),
    )
        .prop_map(
            |(id, finished_at_ms, duration_ms, exit_status, output_bytes, output_truncated)| {
                Request::CmdEnd(CmdEndEvent {
                    id,
                    finished_at_ms,
                    duration_ms,
                    exit_status,
                    output_bytes,
                    output_truncated,
                })
            },
        )
}

/// Every request a client can send. The path requests need a non-empty path.
fn request() -> impl Strategy<Value = Request> {
    let subscribe = [(); 3].map(|()| prop::option::of(path(0)));
    prop_oneof![
        any::<u32>().prop_map(Request::Hello),
        path(1).prop_map(Request::Status),
        path(1).prop_map(Request::PromptStatus),
        (path(1), any::<u64>(), any::<bool>()).prop_map(|(path, wait_ms, after_command)| {
            Request::PromptStatusWait {
                path,
                wait: Duration::from_millis(wait_ms),
                after_command,
            }
        }),
        cmd_start(),
        cmd_end(),
        subscribe.prop_map(|[cwd, shell_cwd, watch_cwd]| {
            Request::Subscribe(SubscribeSpec {
                cwd,
                shell_cwd,
                watch_cwd,
            })
        }),
        Just(Request::Version),
        Just(Request::Shutdown),
        Just(Request::Quit),
    ]
}

fn response() -> impl Strategy<Value = Response> {
    prop_oneof![
        any::<u32>().prop_map(Response::Hello),
        prop::option::of(status()).prop_map(Response::Status),
        prop::option::of(status()).prop_map(Response::Refreshing),
        status().prop_map(Response::Branch),
        status().prop_map(Response::Recent),
        Just(Response::Ack),
        (
            text(0),
            prop::option::of(path(0)),
            prop::option::of(text(0))
        )
            .prop_map(|(topic, cwd, id)| Response::Event(EventPayload { topic, cwd, id })),
        any::<i64>().prop_map(Response::Ping),
        (text(0), any::<u32>(), text(0), text(0)).prop_map(|(binary, proto, schema, build)| {
            Response::Version(DaemonVersion {
                binary,
                proto,
                schema,
                build,
            })
        }),
        text(0).prop_map(Response::Err),
    ]
}

/// An encoded message with one short run replaced by arbitrary text, so that
/// decoding gets past the opcode and into the field parsers.
fn damaged(line: impl Strategy<Value = String>) -> impl Strategy<Value = String> {
    let junk = prop_oneof![
        text(0),
        "[ =%+-]{0,3}[0-9A-Fa-f]{0,3}",
        Just("%FF".to_string()),
    ];
    (line, any::<prop::sample::Index>(), 0..4_usize, junk).prop_map(
        |(mut line, at, removed, junk)| {
            // Encoded messages are ASCII, so every index is a char boundary.
            let start = at.index(line.len() + 1);
            let end = (start + removed).min(line.len());
            line.replace_range(start..end, &junk);
            line
        },
    )
}

/// Reorder the `key=value` fields after the first `fixed` tokens and mix in
/// keys from a newer peer.
fn rearrange(line: &str, fixed: usize, order: &[u32]) -> String {
    let mut tokens: Vec<&str> = line.split(' ').collect();
    let mut fields = tokens.split_off(fixed);
    fields.extend(["future=1", "future_text=%F0%9F%90%9A"]);
    assert!(fields.len() <= order.len());
    let mut keyed: Vec<_> = order.iter().zip(fields).collect();
    keyed.sort();
    tokens.extend(keyed.into_iter().map(|(_, field)| field));
    tokens.join(" ")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn requests_round_trip_as_one_frame(request in request(), eol in prop_oneof!["\n", "\r\n"]) {
        let line = encode_request(&request);
        prop_assert!(line.bytes().all(|b| (b' '..=b'~').contains(&b)), "{line:?}");
        prop_assert_eq!(decode_request(&(line + &eol)), Ok(request));
    }

    #[test]
    fn responses_round_trip_as_one_frame(response in response(), eol in prop_oneof!["\n", "\r\n"]) {
        let line = encode_response(&response);
        prop_assert!(line.bytes().all(|b| (b' '..=b'~').contains(&b)), "{line:?}");
        prop_assert_eq!(decode_response(&(line + &eol)), Ok(response));
    }

    #[test]
    fn request_fields_can_be_reordered_and_extended(
        request in request(),
        order in any::<[u32; 16]>(),
    ) {
        let fixed = match request {
            Request::PromptStatusWait { .. } => 2,
            Request::CmdStart(_) | Request::CmdEnd(_) | Request::Subscribe(_) => 1,
            _ => return Ok(()),
        };
        let line = rearrange(&encode_request(&request), fixed, &order);
        prop_assert_eq!(decode_request(&line), Ok(request), "{}", line);
    }

    #[test]
    fn response_fields_can_be_reordered_and_extended(
        response in response(),
        order in any::<[u32; 16]>(),
    ) {
        if !matches!(
            response,
            Response::Status(Some(_))
                | Response::Refreshing(Some(_))
                | Response::Branch(_)
                | Response::Recent(_)
                | Response::Event(_)
                | Response::Version(_)
        ) {
            return Ok(());
        }
        let line = rearrange(&encode_response(&response), 1, &order);
        prop_assert_eq!(decode_response(&line), Ok(response), "{}", line);
    }

    /// Hostile input must not panic, and anything accepted must mean the same
    /// thing after being encoded again.
    #[test]
    fn hostile_requests_are_rejected_or_stable(
        line in prop_oneof![1 => text(0), 4 => damaged(request().prop_map(|r| encode_request(&r)))],
    ) {
        if let Ok(request) = decode_request(&line) {
            prop_assert_eq!(decode_request(&encode_request(&request)), Ok(request));
        }
    }

    #[test]
    fn hostile_responses_are_rejected_or_stable(
        line in prop_oneof![1 => text(0), 4 => damaged(response().prop_map(|r| encode_response(&r)))],
    ) {
        if let Ok(response) = decode_response(&line) {
            prop_assert_eq!(decode_response(&encode_response(&response)), Ok(response));
        }
    }

    /// Escapes can spell any bytes, but only valid UTF-8 may come out.
    #[test]
    fn escaped_bytes_decode_only_as_utf8(
        bytes in prop_oneof![
            prop::collection::vec(any::<u8>(), 0..8),
            text(0).prop_map(String::into_bytes),
        ],
        lowercase in any::<bool>(),
    ) {
        let escaped: String = bytes
            .iter()
            .map(|b| if lowercase { format!("%{b:02x}") } else { format!("%{b:02X}") })
            .collect();
        let expected = String::from_utf8(bytes)
            .map_err(|_| ProtoError::Malformed("decoded bytes are not valid UTF-8"));
        prop_assert_eq!(percent_decode(&escaped), expected);
    }

    /// The frame is the bytes up to the first newline within the limit. It
    /// must not depend on how reads are split up, and must leave the rest of
    /// the stream unread.
    #[test]
    fn frames_match_reference_for_any_bytes_and_chunking(
        input in prop::collection::vec(
            prop_oneof![1 => Just(b'\n'), 4 => b' '..=b'~', 1 => any::<u8>()],
            0..48,
        ),
        limit in 0..32_usize,
        chunk in 1..16_usize,
    ) {
        let window = &input[..limit.min(input.len())];
        let newline = window.iter().position(|&b| b == b'\n');
        let consumed = newline.map_or(window.len(), |at| at + 1);
        let expected = newline.and_then(|_| std::str::from_utf8(&input[..consumed]).ok());

        let mut reader = BufReader::with_capacity(chunk, input.as_slice());
        let mut line = "previous frame".to_string();
        let result = read_frame(&mut reader, &mut line, limit as u64);
        prop_assert_eq!(result.is_ok(), expected.is_some());
        if let Some(expected) = expected {
            prop_assert_eq!(line, expected);
        }
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest)?;
        prop_assert_eq!(rest, &input[consumed..]);
    }
}
