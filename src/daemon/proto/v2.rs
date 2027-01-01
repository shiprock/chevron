//! JSON Lines frames after the positional HELLO 2 greeting.
use super::{
    CmdEndEvent, CmdStartEvent, DaemonVersion, EventPayload, Request, Response, SubscribeSpec,
    hex_nibble,
};
use crate::segments::git::RepoStatus;
use serde::de::{self, DeserializeOwned, DeserializeSeed, Error as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::os::unix::ffi::OsStrExt;
use std::sync::OnceLock;

pub(crate) const VERSION: u32 = 2;
pub(crate) const LIMIT: u64 = 16 * 1024;

// Serde normally ignores duplicate unknown fields. Check every key, including
// escaped aliases and nested extensions, before interpreting the operation.
struct Strict<'a> {
    depth: u8,
    remaining: &'a mut usize,
}

impl Strict<'_> {
    fn child<E: de::Error>(&mut self) -> Result<Strict<'_>, E> {
        *self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| E::custom("field limit"))?;
        Ok(Strict {
            depth: self.depth + 1,
            remaining: self.remaining,
        })
    }
}

impl<'de> DeserializeSeed<'de> for Strict<'_> {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}
impl<'de> de::Visitor<'de> for Strict<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bounded JSON with integer numbers")
    }
    fn visit_map<A: de::MapAccess<'de>>(mut self, mut fields: A) -> Result<Value, A::Error> {
        if self.depth >= 4 {
            return Err(A::Error::custom("nesting limit"));
        }
        let mut obj = serde_json::Map::new();
        while let Some(key) = fields.next_key::<String>()? {
            if obj.contains_key(&key) {
                return Err(A::Error::custom("duplicate key"));
            }
            obj.insert(key, fields.next_value_seed(self.child()?)?);
        }
        Ok(Value::Object(obj))
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        if self.depth >= 4 {
            return Err(A::Error::custom("nesting limit"));
        }
        let mut values = Vec::new();
        // Count only present elements, including the last slot at the limit.
        while let Some(value) = seq.next_element_seed(Strict {
            depth: self.depth + 1,
            remaining: self.remaining,
        })? {
            *self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or_else(|| A::Error::custom("field limit"))?;
            values.push(value);
        }
        Ok(Value::Array(values))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}

fn strict_object(frame: &str) -> Option<Value> {
    let line = frame.strip_suffix('\n')?;
    if frame.len() as u64 > LIMIT || line.contains(['\r', '\n']) {
        return None;
    }
    let mut d = serde_json::Deserializer::from_str(line);
    let value = Strict {
        depth: 0,
        remaining: &mut 64,
    }
    .deserialize(&mut d)
    .ok()?;
    d.end().ok()?;
    value.as_object()?;
    Some(value)
}

pub(super) fn decode<T: DeserializeOwned>(frame: &str) -> Option<T> {
    serde_json::from_value(strict_object(frame)?).ok()
}

// Caller appends the single LF after the complete frame passes the bound.
pub(crate) fn encode(value: &impl Serialize) -> Option<String> {
    let line = serde_json::to_string(value).ok()?;
    ((line.len() as u64) < LIMIT).then_some(line)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum Call {
    Version,
    Stats,
    Status {
        #[serde(with = "path")]
        path: Vec<u8>,
    },
    Prompt {
        #[serde(with = "path")]
        path: Vec<u8>,
        wait_ms: u64,
        after_cmd: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_us: Option<u64>,
    },
    CmdStart(CmdStartEvent),
    CmdEnd(CmdEndEvent),
    Subscribe(SubscribeSpec),
    Quit,
    Shutdown,
    #[serde(other)]
    Unknown,
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
fn valid_path(bytes: &[u8]) -> bool {
    bytes.starts_with(b"/") && !bytes.contains(&0)
}

// The connection selects the protocol. Each work request supplies the
// two remaining compatibility dimensions, without an extra round trip.
#[derive(Serialize)]
struct Frame<'a> {
    client: ClientVersion<'static>,
    #[serde(flatten)]
    call: &'a Call,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct ClientVersion<'a> {
    binary: &'a str,
    schema: &'a str,
}

const LOCAL: ClientVersion<'static> = ClientVersion {
    binary: env!("CARGO_PKG_VERSION"),
    schema: crate::daemon::state::CURRENT_SCHEMA_VERSION,
};

impl DaemonVersion {
    pub(crate) fn compatible(&self) -> bool {
        self.proto == VERSION && self.binary == LOCAL.binary && self.schema == LOCAL.schema
    }
}

impl Call {
    pub(crate) fn recovery(&self) -> bool {
        matches!(self, Self::Version | Self::Shutdown | Self::Quit)
    }

    pub(crate) fn encode(&self) -> Option<String> {
        if self.recovery() {
            return encode(self);
        }
        encode(&Frame {
            client: LOCAL,
            call: self,
        })
    }

    pub(crate) fn parse(frame: &str) -> Result<Self, &'static str> {
        let object = strict_object(frame).ok_or("malformed")?;
        let compatible = ClientVersion::deserialize(&object["client"]).is_ok_and(|v| v == LOCAL);
        let call: Self = serde_json::from_value(object).map_err(|_| "malformed")?;
        let valid = match &call {
            Self::Status { path } | Self::Prompt { path, .. } => valid_path(path),
            Self::Subscribe(spec) => [&spec.cwd, &spec.shell_cwd, &spec.watch_cwd]
                .into_iter()
                .flatten()
                .all(|p| valid_path(p.as_os_str().as_bytes())),
            Self::CmdStart(e) => {
                valid_id(&e.id)
                    && valid_id(&e.session_id)
                    && valid_path(e.cwd.as_os_str().as_bytes())
            }
            Self::CmdEnd(e) => {
                valid_id(&e.id)
                    && i64::try_from(e.duration_ms).is_ok()
                    && e.output_bytes.is_none_or(|n| n >= 0)
            }
            _ => true,
        };
        if !valid {
            return Err("malformed");
        }
        if !call.recovery() && !matches!(call, Self::Unknown) && !compatible {
            return Err("incompatible");
        }
        Ok(call)
    }
    pub(crate) fn from_request(r: &Request) -> Option<Self> {
        Some(match r {
            Request::Version => Self::Version,
            Request::Shutdown => Self::Shutdown,
            Request::Subscribe(spec) => Self::Subscribe(spec.clone()),
            Request::Status(p) => Self::Status {
                path: p.as_os_str().as_bytes().to_vec(),
            },
            Request::PromptStatusWait {
                path,
                wait,
                after_command,
            } => Self::Prompt {
                path: path.as_os_str().as_bytes().to_vec(),
                wait_ms: wait.as_millis().try_into().ok()?,
                after_cmd: *after_command,
                end_us: None,
            },
            Request::CmdStart(e) => Self::CmdStart(e.clone()),
            Request::CmdEnd(e) => Self::CmdEnd(e.clone()),
            _ => return None,
        })
    }
    pub(crate) fn history_id(&self) -> Option<&str> {
        match self {
            Self::CmdStart(e) => Some(&e.id),
            Self::CmdEnd(e) => Some(&e.id),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Greeting {
    #[serde(flatten)]
    pub version: DaemonVersion,
    instance: String,
    caps: Vec<String>,
}
impl Greeting {
    pub(crate) fn new(can_shutdown: bool) -> Self {
        static INSTANCE: OnceLock<String> = OnceLock::new();
        let mut caps = vec!["history".into(), "subscribe".into(), "stats".into()];
        if can_shutdown {
            caps.push("shutdown".into());
        }
        Self {
            version: DaemonVersion {
                binary: LOCAL.binary.into(),
                build: env!("CHEVRON_BUILD_ID").into(),
                proto: VERSION,
                schema: LOCAL.schema.into(),
            },
            instance: INSTANCE.get_or_init(new_id).clone(),
            caps,
        }
    }
    pub(crate) fn supports(&self, call: &Call) -> bool {
        self.version.proto == VERSION
            && valid_id(&self.instance)
            && (call.recovery() || self.version.compatible())
            && match call {
                Call::Stats => self.caps.iter().any(|s| s == "stats"),
                Call::Shutdown => self.caps.iter().any(|s| s == "shutdown"),
                Call::Subscribe(_) => self.caps.iter().any(|s| s == "subscribe"),
                Call::CmdStart(_) | Call::CmdEnd(_) => self.caps.iter().any(|s| s == "history"),
                _ => true,
            }
    }
}
pub(crate) fn new_id() -> String {
    ulid::Ulid::generate().to_string()
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Reply {
    pub request_id: String,
    #[serde(flatten)]
    pub body: Answer,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum Answer {
    Hello(Greeting),
    Version(Greeting),
    Stats(crate::daemon::state::CacheStats),
    Git(Git),
    Subscribed,
    Ack {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Err {
        code: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub(crate) enum Git {
    Fresh(RepoStatus),
    Recent(RepoStatus),
    Branch {
        repo_name: String,
        branch: String,
        detached: bool,
    },
    None,
}

impl Answer {
    pub(crate) fn error(code: &str) -> Self {
        Self::Err { code: code.into() }
    }
    pub(crate) fn status(resp: Response) -> Self {
        Self::Git(match resp {
            Response::Status(Some(s)) => Git::Fresh(s),
            Response::Status(None) => Git::None,
            Response::Recent(s) => Git::Recent(s),
            Response::Branch(s) => Git::Branch {
                repo_name: s.repo_name,
                branch: s.branch,
                detached: s.detached,
            },
            _ => return Self::error("unavailable"),
        })
    }
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let reply: Reply = decode(line)?;
        ulid::Ulid::from_string(&reply.request_id).ok()?;
        Some(reply.body)
    }
    pub(crate) fn response(self, call: &Call) -> Option<Response> {
        Some(match (self, call) {
            (Self::Version(v), Call::Version) if v.version.proto == VERSION => {
                Response::Version(v.version)
            }
            (Self::Ack { id: None }, Call::Shutdown) | (Self::Subscribed, Call::Subscribe(_)) => {
                Response::Ack
            }
            (Self::Ack { id: Some(id) }, _) if call.history_id() == Some(&id) => Response::Ack,
            (Self::Git(Git::None), Call::Prompt { .. } | Call::Status { .. }) => {
                Response::Status(None)
            }
            (Self::Git(Git::Fresh(s)), Call::Prompt { .. } | Call::Status { .. }) => {
                Response::Status(Some(s))
            }
            (
                Self::Git(Git::Recent(s)),
                Call::Prompt {
                    after_cmd: false, ..
                },
            ) => Response::Recent(s),
            (
                Self::Git(Git::Branch {
                    repo_name,
                    branch,
                    detached,
                }),
                Call::Prompt { .. },
            ) => Response::Branch(RepoStatus {
                repo_name,
                branch,
                detached,
                ..RepoStatus::default()
            }),
            _ => return None,
        })
    }
}
// Unsolicited frames follow SUBSCRIBED. They have no request ID.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum Notification {
    Event(EventPayload),
    Ping { timestamp_ms: i64 },
}

impl Notification {
    pub(crate) fn parse(frame: &str) -> Option<Response> {
        decode::<Self>(frame).map(Self::into_response)
    }

    pub(crate) fn into_response(self) -> Response {
        match self {
            Self::Event(event) => Response::Event(event),
            Self::Ping { timestamp_ms } => Response::Ping(timestamp_ms),
        }
    }
}

pub(super) mod optional_path {
    use serde::{Deserializer, Serializer};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::{ffi::OsString, path::PathBuf};

    #[allow(clippy::ref_option)] // Serde passes the field by reference to serialize_with.
    pub fn serialize<S: Serializer>(
        value: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(p) => super::path::serialize(p.as_os_str().as_bytes(), serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<PathBuf>, D::Error> {
        let bytes = super::path::deserialize(de)?;
        Ok(Some(PathBuf::from(OsString::from_vec(bytes))))
    }
}

// JSON strings stay readable. Only a non-UTF-8 path needs a tagged byte form.
// A literal "%FF" in a normal string is never interpreted as an escape.
pub(super) mod path {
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

pub(super) fn escape(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    const HEX: &[u8] = b"0123456789ABCDEF";
    if bytes.iter().copied().all(literal) {
        return String::from_utf8_lossy(bytes);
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

pub(super) fn unescape(s: &str) -> Option<Vec<u8>> {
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

#[cfg(kani)]
mod proofs {
    use super::unescape;

    // One percent token, including both possible truncations.
    #[kani::proof]
    #[kani::unwind(4)]
    fn percent_escape_decodes_exactly_two_hex_digits() {
        let [hi, lo]: [u8; 2] = kani::any();
        let bytes = [b'%', hi, lo];
        let len: usize = kani::any();
        kani::assume((1..=3).contains(&len));
        if let Ok(token) = std::str::from_utf8(&bytes[..len]) {
            let decoded = unescape(token);
            match (
                len,
                char::from(hi).to_digit(16),
                char::from(lo).to_digit(16),
            ) {
                (3, Some(high), Some(low)) => {
                    assert!(decoded.as_deref() == Some(&[(high * 16 + low) as u8][..]));
                }
                _ => assert!(decoded.is_none()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Enumerating this small domain is cheaper than symbolically executing
    // String growth. Three bytes cover adjacent escapes and mixed literals.
    #[test]
    #[ignore = "exhaustive byte enumeration runs in the Kani CI job"]
    fn path_bytes_round_trip_exhaustively() {
        for len in 0..=3 {
            for n in 0..(1_u32 << (8 * len)) {
                let input = &n.to_le_bytes()[..len];
                let encoded = escape(input);
                assert!(encoded.len() <= 3 * len, "{input:?}");
                assert!(encoded.bytes().all(|b| b.is_ascii_graphic()), "{input:?}");
                assert_eq!(unescape(&encoded).as_deref(), Some(input));
            }
        }
    }

    #[test]
    fn subscription_filters_and_events_preserve_raw_paths() {
        use std::os::unix::ffi::OsStringExt;
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(b"/a\n%\xff".to_vec()));
        let spec = SubscribeSpec {
            shell_cwd: Some(path.clone()),
            watch_cwd: Some(path.clone()),
            cwd: None,
        };
        let encoded = Call::Subscribe(spec.clone()).encode().unwrap();
        assert!(
            matches!(Call::parse(&format!("{encoded}\n")), Ok(Call::Subscribe(decoded)) if decoded == spec)
        );
        for field in ["cwd", "shell_cwd", "watch_cwd"] {
            for invalid in [r#""relative""#, r#""/bad\u0000""#, r#"{"pct":"/%GG"}"#] {
                let frame = format!("{{\"op\":\"SUBSCRIBE\",\"{field}\":{invalid}}}\n");
                assert!(matches!(Call::parse(&frame), Err("malformed")), "{frame}");
            }
        }
        let event = EventPayload {
            topic: "git".into(),
            cwd: Some(path),
            id: None,
        };
        let encoded = encode(&Notification::Event(event.clone())).unwrap();
        assert_eq!(
            Notification::parse(&format!("{encoded}\n")),
            Some(Response::Event(event))
        );
    }

    #[test]
    fn require_capabilities_and_operation_specific_acknowledgments() {
        let mut greeting = Greeting::new(false);
        let subscribe = Call::Subscribe(SubscribeSpec::default());
        assert!(greeting.supports(&subscribe));
        assert!(greeting.supports(&Call::Stats));
        assert!(matches!(
            Call::parse("{\"op\":\"STATS\"}\n"),
            Err("incompatible")
        ));
        assert!(matches!(
            Call::parse(&format!("{}\n", Call::Stats.encode().unwrap())),
            Ok(Call::Stats)
        ));
        assert!(!greeting.supports(&Call::Shutdown));
        greeting.caps.clear();
        assert!(!greeting.supports(&Call::Stats));
        assert!(!greeting.supports(&subscribe));
        assert!(Answer::Subscribed.response(&Call::Shutdown).is_none());
        assert!(Answer::Ack { id: None }.response(&subscribe).is_none());
        assert!(
            Answer::Ack {
                id: Some("id".into())
            }
            .response(&Call::Shutdown)
            .is_none()
        );
    }

    #[test]
    fn numeric_tags_cannot_select_a_variant_by_index() {
        for index in 0..8 {
            assert!(
                Call::parse(&format!("{{\"op\":{index}}}\n")).is_err(),
                "{index}"
            );
        }
    }

    #[test]
    fn strict_extensions_share_the_frame_budget() {
        let version = |extra: &str| Call::parse(&format!("{{\"op\":\"VERSION\",{extra}}}\n"));
        for bad in [
            r#""x":{"a":1,"\u0061":2}"#,
            r#""x":[[[[]]]]"#,
            r#""x":18446744073709551616"#,
            r#""x":-9223372036854775809"#,
            r#""x":1.5"#,
            r#""x":1e2"#,
            r#""x":0} {"op":"QUIT""#,
        ] {
            assert!(version(bad).is_err(), "{bad}");
        }
        assert!(version(r#""x":[[[]]]"#).is_ok());
        for n in [62, 63] {
            let extra = format!("\"x\":[{}]", vec!["0"; n].join(","));
            assert_eq!(version(&extra).is_ok(), n == 62);
        }
    }

    #[test]
    fn byte_paths_are_lossless_and_distinct() {
        for path in [b"/space %FF\n".to_vec(), b"/space \xff\n".to_vec()] {
            let line = Call::Status { path: path.clone() }.encode().unwrap();
            assert!(!line.contains('\n'));
            assert!(
                matches!(Call::parse(&format!("{line}\n")),Ok(Call::Status{path:p}) if p==path)
            );
        }
        assert!(matches!(
            Call::parse("{\"op\":\"STATUS\",\"path\":{\"pct\":\"/%00\"}}\n"),
            Err("malformed")
        ));
    }

    #[test]
    fn reject_wrong_ack_and_out_of_range_history() {
        let end = |exit: &str, duration: &str| {
            Call::parse(&format!(
                "{{\"client\":{{\"binary\":\"{}\",\"schema\":\"{}\"}},\"op\":\"CMD_END\",\"id\":\"a\",\"finished_at\":0,\"exit\":{exit},\"duration_ms\":{duration}}}\n",
                env!("CARGO_PKG_VERSION"),
                crate::daemon::state::CURRENT_SCHEMA_VERSION
            ))
        };
        assert!(end("2147483648", "0").is_err());
        assert!(end("0", "9223372036854775808").is_err());
        let call = end("-2147483648", "9223372036854775807").unwrap();
        assert!(
            Answer::Ack {
                id: Some("b".into())
            }
            .response(&call)
            .is_none()
        );
        assert!(Answer::Ack { id: None }.response(&call).is_none());
    }

    #[test]
    fn git_operation_does_not_shadow_the_opcode_or_freshness() {
        let s = RepoStatus {
            state: Some(crate::segments::git::OpState::CherryPick),
            modified: u32::MAX,
            ..RepoStatus::default()
        };
        let reply = Reply {
            request_id: new_id(),
            body: Answer::status(Response::Status(Some(s.clone()))),
        };
        let frame = format!("{}\n", encode(&reply).unwrap());
        assert!(frame.contains("\"operation\":\"cherry\""));
        assert_eq!(
            Answer::parse(&frame).unwrap().response(&Call::Status {
                path: b"/".to_vec()
            }),
            Some(Response::Status(Some(s)))
        );
        assert!(Answer::parse(&frame.replace("4294967295", "4294967296")).is_none());
    }

    #[test]
    fn limit_is_on_encoded_bytes_including_lf() {
        let worst = "\u{1b}".repeat(4096);
        assert!(encode(&serde_json::json!({"value":worst})).is_none());
        assert!(encode(&serde_json::json!({"value":{"pct":escape(worst.as_bytes())}})).is_some());
        let overhead = encode(&serde_json::json!({"value":""})).unwrap().len() + 1;
        let n = usize::try_from(LIMIT).unwrap() - overhead;
        assert!(encode(&serde_json::json!({"value":"x".repeat(n)})).is_some());
        assert!(encode(&serde_json::json!({"value":"x".repeat(n+1)})).is_none());
    }
}
