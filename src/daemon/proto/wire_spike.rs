//! Test-only V2 codec spike. Run the ignored benchmark in release mode.
//! Both codecs produce the same owned messages. This subset covers the
//! measured shapes, not the full V2 validation or negotiation rules.

use super::{hex_nibble, read_frame};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::hint::black_box;
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;

const LIMIT: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "SCREAMING_SNAKE_CASE")]
enum Message {
    Prompt {
        #[serde(with = "path")]
        path: Vec<u8>,
        wait_ms: u64,
        after_cmd: bool,
    },
    Git {
        state: String,
        repo_name: String,
        branch: String,
        detached: bool,
        rev: String,
        age_ms: u64,
        staged: u32,
        modified: u32,
        untracked: u32,
        conflicted: u32,
        ahead: u32,
        behind: u32,
        stashed: u32,
    },
    Event {
        seq: u64,
        #[serde(rename = "type")]
        topic: String,
        #[serde(with = "path")]
        path: Vec<u8>,
        rev: String,
    },
    CmdStart {
        id: String,
        session: String,
        host: String,
        #[serde(with = "path")]
        cwd: Vec<u8>,
        started_at: i64,
        cmd: String,
    },
}

// JSON strings stay readable. Only a non-UTF-8 path needs a tagged byte form.
// A literal "%FF" in a normal string is never interpreted as an escape.
mod path {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Escaped {
        pct: String,
    }

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        match std::str::from_utf8(bytes) {
            Ok(text) => serializer.serialize_str(text),
            Err(_) => Escaped {
                pct: super::escape(bytes).into_owned(),
            }
            .serialize(serializer),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<u8>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Owned {
            Text(String),
            Escaped { pct: String },
        }
        match Owned::deserialize(de)? {
            Owned::Text(s) => Ok(s.into_bytes()),
            Owned::Escaped { pct } => {
                super::unescape(&pct).ok_or_else(|| serde::de::Error::custom("invalid path escape"))
            }
        }
    }
}

fn literal(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~/:@+,".contains(&b)
}

fn escape(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    const HEX: &[u8] = b"0123456789ABCDEF";
    if bytes.iter().copied().all(literal) {
        return std::str::from_utf8(bytes).unwrap().into();
    }
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if literal(b) {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 15)]));
        }
    }
    out.into()
}

fn unescape(s: &str) -> Option<Vec<u8>> {
    let mut bytes = s.bytes();
    let mut out = Vec::with_capacity(s.len());
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            hex_nibble(bytes.next()?).ok()? << 4 | hex_nibble(bytes.next()?).ok()?
        } else if literal(b) {
            b
        } else {
            return None;
        });
    }
    Some(out)
}

fn text(s: &str) -> Option<String> {
    String::from_utf8(unescape(s)?).ok()
}

fn keyed(m: &Message) -> String {
    let mut out = String::with_capacity(192);
    match m {
        Message::Prompt {
            path,
            wait_ms,
            after_cmd,
        } => write!(
            out,
            "PROMPT path={} wait_ms={wait_ms} after_cmd={after_cmd}",
            escape(path)
        ),
        Message::Git {
            state,
            repo_name,
            branch,
            detached,
            rev,
            age_ms,
            staged,
            modified,
            untracked,
            conflicted,
            ahead,
            behind,
            stashed,
        } => write!(
            out,
            "GIT state={} repo_name={} branch={} detached={detached} rev={} age_ms={age_ms} \
             staged={staged} modified={modified} untracked={untracked} conflicted={conflicted} \
             ahead={ahead} behind={behind} stashed={stashed}",
            escape(state.as_bytes()),
            escape(repo_name.as_bytes()),
            escape(branch.as_bytes()),
            escape(rev.as_bytes())
        ),
        Message::Event {
            seq,
            topic,
            path,
            rev,
        } => write!(
            out,
            "EVENT seq={seq} type={} path={} rev={}",
            escape(topic.as_bytes()),
            escape(path),
            escape(rev.as_bytes())
        ),
        Message::CmdStart {
            id,
            session,
            host,
            cwd,
            started_at,
            cmd,
        } => write!(
            out,
            "CMD_START id={} session={} host={} cwd={} started_at={started_at} cmd={}",
            escape(id.as_bytes()),
            escape(session.as_bytes()),
            escape(host.as_bytes()),
            escape(cwd),
            escape(cmd.as_bytes())
        ),
    }
    .unwrap();
    out
}

// Select required fields without assuming order. Match Serde's handling
// of unknown keys and duplicate known keys in the measured schema.
fn fields<'a, const N: usize>(line: &'a str, names: [&str; N]) -> Option<[&'a str; N]> {
    let mut values = [None; N];
    for (pos, field) in line.split(' ').enumerate() {
        let (key, value) = field.split_once('=')?;
        // The encoder emits fields in schema order. Still accept permutations.
        let i = if names.get(pos) == Some(&key) {
            pos
        } else if let Some(i) = names.iter().position(|&name| name == key) {
            i
        } else {
            continue;
        };
        if values[i].replace(value).is_some() {
            return None;
        }
    }
    values
        .iter()
        .all(Option::is_some)
        .then(|| values.map(Option::unwrap))
}

fn parse_keyed(line: &str) -> Option<Message> {
    let (op, rest) = line.split_once(' ')?;
    Some(match op {
        "PROMPT" => {
            let [path, wait, after] = fields(rest, ["path", "wait_ms", "after_cmd"])?;
            Message::Prompt {
                path: unescape(path)?,
                wait_ms: wait.parse().ok()?,
                after_cmd: after.parse().ok()?,
            }
        }
        "GIT" => {
            let [
                state,
                repo,
                branch,
                detached,
                rev,
                age,
                staged,
                modified,
                untracked,
                conflicted,
                ahead,
                behind,
                stashed,
            ] = fields(
                rest,
                [
                    "state",
                    "repo_name",
                    "branch",
                    "detached",
                    "rev",
                    "age_ms",
                    "staged",
                    "modified",
                    "untracked",
                    "conflicted",
                    "ahead",
                    "behind",
                    "stashed",
                ],
            )?;
            Message::Git {
                state: text(state)?,
                repo_name: text(repo)?,
                branch: text(branch)?,
                detached: detached.parse().ok()?,
                rev: text(rev)?,
                age_ms: age.parse().ok()?,
                staged: staged.parse().ok()?,
                modified: modified.parse().ok()?,
                untracked: untracked.parse().ok()?,
                conflicted: conflicted.parse().ok()?,
                ahead: ahead.parse().ok()?,
                behind: behind.parse().ok()?,
                stashed: stashed.parse().ok()?,
            }
        }
        "EVENT" => {
            let [seq, topic, path, rev] = fields(rest, ["seq", "type", "path", "rev"])?;
            Message::Event {
                seq: seq.parse().ok()?,
                topic: text(topic)?,
                path: unescape(path)?,
                rev: text(rev)?,
            }
        }
        "CMD_START" => {
            let [id, session, host, cwd, start, cmd] =
                fields(rest, ["id", "session", "host", "cwd", "started_at", "cmd"])?;
            Message::CmdStart {
                id: text(id)?,
                session: text(session)?,
                host: text(host)?,
                cwd: unescape(cwd)?,
                started_at: start.parse().ok()?,
                cmd: text(cmd)?,
            }
        }
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy)]
enum Codec {
    Keyed,
    Json,
}

impl Codec {
    fn encode(self, m: &Message) -> Option<String> {
        let mut s = match self {
            Self::Keyed => keyed(m),
            Self::Json => serde_json::to_string(m).ok()?,
        };
        s.push('\n');
        (s.len() <= LIMIT).then_some(s)
    }

    fn decode(self, frame: &str) -> Option<Message> {
        let line = frame.strip_suffix('\n')?;
        if frame.len() > LIMIT || line.contains(['\r', '\n']) {
            return None;
        }
        let m = match self {
            Self::Keyed => parse_keyed(line)?,
            Self::Json => serde_json::from_str(line).ok()?,
        };
        let path = match &m {
            Message::Prompt { path, .. }
            | Message::Event { path, .. }
            | Message::CmdStart { cwd: path, .. } => path,
            Message::Git { .. } => return Some(m),
        };
        (path.starts_with(b"/") && !path.contains(&0)).then_some(m)
    }
}

fn prompt(path: &[u8]) -> Message {
    Message::Prompt {
        path: path.to_vec(),
        wait_ms: 300,
        after_cmd: false,
    }
}

fn history(cmd: String) -> Message {
    Message::CmdStart {
        id: "01JDSV7KCX1JPW2N35KFK8GTWQ".into(),
        session: "01JDSV7KCX1JPW2N35KFK8GTWR".into(),
        host: "laptop".into(),
        cwd: b"/Users/dev/src/chevron".to_vec(),
        started_at: 1_800_000_000_123,
        cmd,
    }
}

fn cases() -> Vec<(&'static str, Message)> {
    let root = b"/Users/dev/src/chevron";
    vec![
        ("prompt", prompt(root)),
        (
            "git",
            Message::Git {
                state: "fresh".into(),
                repo_name: "chevron".into(),
                branch: "feature/live-prompt".into(),
                detached: false,
                rev: "r7:12".into(),
                age_ms: 3,
                staged: 2,
                modified: 12,
                untracked: 4,
                conflicted: 0,
                ahead: 1,
                behind: 0,
                stashed: 3,
            },
        ),
        (
            "event",
            Message::Event {
                seq: 12,
                topic: "git".into(),
                path: root.to_vec(),
                rev: "r7:13".into(),
            },
        ),
        ("byte_path", prompt(b"/work/50% done/\xff\xfe")),
        (
            "history",
            history("git commit -m \"fix: preserve $PATH and 50%\"\n# café / 東京".into()),
        ),
        ("ascii", history("a".repeat(3328))),
        ("paste", history("echo \"a b\" && echo 東京\n".repeat(128))),
    ]
}

#[test]
fn equivalent_messages() {
    for codec in [Codec::Keyed, Codec::Json] {
        for (_, m) in cases() {
            let frame = codec.encode(&m).unwrap();
            assert_eq!(codec.decode(&frame).as_ref(), Some(&m));
            assert!(codec.decode(frame.trim_end()).is_none());
        }
        let mut path = b"/".to_vec();
        path.extend(1..=255);
        for m in [prompt(&path), prompt(b"/%FF"), prompt(b"/a\nb\t\"\\")] {
            assert_eq!(codec.decode(&codec.encode(&m).unwrap()), Some(m));
        }
        let mut path = b"/".to_vec();
        let rest = LIMIT - codec.encode(&prompt(&path)).unwrap().len();
        path.extend(std::iter::repeat_n(b'a', rest));
        let full = codec.encode(&prompt(&path)).unwrap();
        assert_eq!(full.len(), LIMIT);
        assert_eq!(codec.decode(&full), Some(prompt(&path)));
        path.push(b'a');
        assert!(codec.encode(&prompt(&path)).is_none());
        assert!(codec.decode(&format!(" {full}")).is_none());
    }
}

#[test]
fn size_limit_depends_on_escaping() {
    // U+001B expands to six JSON bytes and three keyed bytes.
    let controls = history("\x1b".repeat(4096));
    assert!(Codec::Json.encode(&controls).is_none());
    assert!(Codec::Keyed.encode(&controls).is_some());
    // Most non-ASCII text has the opposite tradeoff.
    let unicode = history("界".repeat(2048));
    assert!(Codec::Keyed.encode(&unicode).is_none());
    assert!(Codec::Json.encode(&unicode).is_some());
}

#[test]
fn field_order_and_future_keys() {
    let keyed = "PROMPT after_cmd=false future=1 path=/work wait_ms=300\n";
    let json =
        "{\"future\":1,\"wait_ms\":300,\"path\":\"/work\",\"after_cmd\":false,\"op\":\"PROMPT\"}\n";
    assert_eq!(Codec::Keyed.decode(keyed), Some(prompt(b"/work")));
    assert_eq!(Codec::Json.decode(json), Some(prompt(b"/work")));
}

#[test]
fn reject_bad_frames() {
    for (kv, json) in [
        ("path=/x path=/y", r#""path":"/x","path":"/y""#),
        ("path=/%FF%Q0", r#""path":{"pct":"/%FF%Q0"}"#),
        ("path=/%00", r#""path":"/\u0000""#),
        ("path=relative", r#""path":"relative""#),
        ("other=/x", r#""other":"/x""#),
    ] {
        let keyed = format!("PROMPT {kv} wait_ms=300 after_cmd=false\n");
        let json = format!("{{\"op\":\"PROMPT\",{json},\"wait_ms\":300,\"after_cmd\":false}}\n");
        assert_eq!(Codec::Keyed.decode(&keyed), None);
        assert_eq!(Codec::Json.decode(&json), None);
    }
}

fn measure<T>(mut op: impl FnMut() -> T, n: u32) -> u128 {
    let start = Instant::now();
    for _ in 0..n {
        black_box(op());
    }
    start.elapsed().as_nanos() / u128::from(n)
}

fn percentile(samples: &mut [u128], pct: usize) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * pct).div_ceil(100) - 1]
}

fn codec_times(name: &str, m: &Message) {
    let mut runs = [
        (Codec::Keyed, Vec::new(), Vec::new()),
        (Codec::Json, Vec::new(), Vec::new()),
    ];
    let n = if matches!(name, "paste" | "ascii") {
        100
    } else {
        2000
    };
    for round in 0..32 {
        runs.reverse();
        for (codec, enc, dec) in &mut runs {
            let frame = codec.encode(m).unwrap();
            assert_eq!(codec.decode(&frame).as_ref(), Some(m));
            let e = measure(|| codec.encode(black_box(m)).unwrap(), n);
            let d = measure(|| codec.decode(black_box(&frame)).unwrap(), n);
            if round >= 2 {
                enc.push(e);
                dec.push(d);
            }
        }
    }
    for (codec, mut enc, mut dec) in runs {
        eprintln!(
            "{name} {codec:?} bytes={} encode_ns={} decode_ns={}",
            codec.encode(m).unwrap().len(),
            percentile(&mut enc, 50),
            percentile(&mut dec, 50)
        );
    }
}

// One persistent Unix stream, full encode/write/read/decode in both directions.
// Deliberately omit shell startup, handshake, cache, filesystem and Git.
fn round_trips(codec: Codec, request: &Message, response: &Message, samples: &mut Vec<u128>) {
    let (client, server) = UnixStream::pair().unwrap();
    for stream in [&client, &server] {
        let timeout = Some(std::time::Duration::from_secs(5));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
    }
    std::thread::scope(|scope| {
        let receive = |peer: &mut BufReader<UnixStream>, line: &mut String| {
            read_frame(peer, line, LIMIT as u64).unwrap();
            codec.decode(line).unwrap()
        };
        scope.spawn(move || {
            let mut peer = BufReader::new(server);
            let mut line = String::new();
            for _ in 0..550 {
                let msg = receive(&mut peer, &mut line);
                assert_eq!(&msg, request);
                peer.get_mut()
                    .write_all(codec.encode(response).unwrap().as_bytes())
                    .unwrap();
            }
        });
        let mut peer = BufReader::new(client);
        let mut line = String::new();
        for i in 0..550 {
            let start = Instant::now();
            peer.get_mut()
                .write_all(codec.encode(request).unwrap().as_bytes())
                .unwrap();
            let msg = receive(&mut peer, &mut line);
            let elapsed = start.elapsed().as_nanos();
            assert_eq!(&msg, response);
            if i >= 50 {
                samples.push(elapsed);
            }
        }
    });
}

#[test]
#[ignore = "timing spike, run with --release --ignored --nocapture"]
fn benchmark_v2() {
    let cases = cases();
    for (name, m) in &cases {
        codec_times(name, m);
    }
    let [("prompt", request), ("git", response), ..] = cases.as_slice() else {
        panic!("expected a prompt and Git response");
    };
    let mut runs = [(Codec::Keyed, Vec::new()), (Codec::Json, Vec::new())];
    for _ in 0..20 {
        runs.reverse();
        for (codec, samples) in &mut runs {
            round_trips(*codec, request, response, samples);
        }
    }
    for (codec, mut samples) in runs {
        eprintln!(
            "socket {codec:?} n={} p50_ns={} p95_ns={} p99_ns={}",
            samples.len(),
            percentile(&mut samples, 50),
            percentile(&mut samples, 95),
            percentile(&mut samples, 99)
        );
    }
}
