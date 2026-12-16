use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use wisp_core::{
    Config, EngineState, ErrorCode, HasErrorCode,
    disk::{CompactParams, CompactResult, DiskReport, TrimResult},
    metrics::MetricsSample,
    resources::{EngineStats, OomEvent},
};

use crate::update::{DowngradeUpdate, InstallUpdate, UpdateState};

pub type RequestId = u64;

pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion {
    major: 1,
    minor: 13,
};
pub const FAST_TASK_VERSION: ProtocolVersion = ProtocolVersion {
    major: 1,
    minor: 12,
};
pub const FAST_TASK_PEER_VERSION: ProtocolVersion = ProtocolVersion {
    major: 1,
    minor: 13,
};
/// The first version whose `disk_compact` takes [`CompactParams`].
pub const COMPACT_PARAMS_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 6 };
/// The first version with the update methods and the `update` topic.
pub const UPDATE_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 7 };
/// The first version whose `EngineStats` names the client that started the engine.
pub const LAZY_START_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 8 };
/// The first version whose `UpdateState` says that an install waits for a restart of Windows.
pub const REBOOT_NOTICE_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 9 };
/// The first version with explicit telemetry preference writes.
pub const TELEMETRY_VERSION: ProtocolVersion = ProtocolVersion {
    major: 1,
    minor: 10,
};
/// The first version with the `quit` topic.
pub const QUIT_VERSION: ProtocolVersion = ProtocolVersion {
    major: 1,
    minor: 11,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub fn is_compatible_with(self, other: Self) -> bool {
        self.major == other.major
    }
}

pub(crate) fn fast_task_version(request: &wisp_agent_proto::task::TaskRequest) -> ProtocolVersion {
    match request {
        wisp_agent_proto::task::TaskRequest::RunPeer { .. } => FAST_TASK_PEER_VERSION,
        _ => FAST_TASK_VERSION,
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub name: String,
    pub version: String,
}

impl PeerInfo {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: wisp_core::VERSION.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: ProtocolVersion,
    pub client: PeerInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAck {
    pub protocol_version: ProtocolVersion,
    pub server: PeerInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello(Hello),
    Request { id: RequestId, method: Method },
    Subscribe { id: RequestId, topic: Topic },
    Unsubscribe { id: RequestId, topic: Topic },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    HelloAck(HelloAck),
    Response(Response),
    Event(Event),
    Error { error: ErrorPayload },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: RequestId,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Result(Reply),
    Error(ErrorPayload),
}

impl From<Result<Reply, ErrorPayload>> for Outcome {
    fn from(result: Result<Reply, ErrorPayload>) -> Self {
        match result {
            Ok(reply) => Self::Result(reply),
            Err(error) => Self::Error(error),
        }
    }
}

macro_rules! methods {
    ($($variant:ident $(($params:ty))? => $name:literal,)+) => {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "name", content = "params")]
        pub enum Method {
            $(
                #[serde(rename = $name)]
                $variant $(($params))?,
            )+
        }

        impl Method {
            pub const NAMES: &[&str] = &[$($name,)+];

            pub fn name(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $name,)+
                }
            }
        }
    };
}

methods! {
    GetState => "get_state",
    StartEngine => "start_engine",
    StopEngine => "stop_engine",
    RestartEngine => "restart_engine",
    ResetEngine(String) => "reset_engine",
    PurgeEngine(String) => "purge_engine",
    GetConfig => "get_config",
    SetConfig(Box<Config>) => "set_config",
    SetConfigWithTelemetry(Box<Config>) => "set_config_with_telemetry",
    GetVersion => "get_version",
    GetEngineVersions => "get_engine_versions",
    Shutdown => "shutdown",
    ShowGui(ShowGui) => "show_gui",
    GetStats => "get_stats",
    FastTask(wisp_agent_proto::task::TaskRequest) => "fast_task",
    DiskUsage => "disk_usage",
    DiskTrim => "disk_trim",
    DiskCompact(Option<CompactParams>) => "disk_compact",
    GetMetrics => "get_metrics",
    GetUpdate => "get_update",
    CheckUpdate => "check_update",
    InstallUpdate(InstallUpdate) => "install_update",
    DowngradeUpdate(DowngradeUpdate) => "downgrade_update",
}

/// The GUI pages a client can ask wispd to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuiPage {
    Dashboard,
    Containers,
    Compose,
    Images,
    Volumes,
    Networks,
    Settings,
    Troubleshoot,
}

impl GuiPage {
    pub const ALL: [Self; 8] = [
        Self::Dashboard,
        Self::Containers,
        Self::Compose,
        Self::Images,
        Self::Volumes,
        Self::Networks,
        Self::Settings,
        Self::Troubleshoot,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Containers => "containers",
            Self::Compose => "compose",
            Self::Images => "images",
            Self::Volumes => "volumes",
            Self::Networks => "networks",
            Self::Settings => "settings",
            Self::Troubleshoot => "troubleshoot",
        }
    }
}

impl fmt::Display for GuiPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown page `{0}`")]
pub struct UnknownPage(String);

impl std::str::FromStr for GuiPage {
    type Err = UnknownPage;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|page| page.as_str() == s)
            .ok_or_else(|| UnknownPage(s.to_owned()))
    }
}

/// Params of `show_gui` and payload of the `show_gui` event. A 1.0 client sends no params; the
/// server reads that as `{}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ShowGui {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<GuiPage>,
}

impl ShowGui {
    pub fn page(page: GuiPage) -> Self {
        Self { page: Some(page) }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Ok,
    FastTask(wisp_agent_proto::task::TaskResult),
    State(EngineState),
    Config(Box<Config>),
    Version(VersionInfo),
    Stats(Box<EngineStats>),
    /// `None` while the engine is not running.
    EngineVersions(Option<EngineVersions>),
    Disk(Box<DiskReport>),
    DiskTrim(TrimResult),
    DiskCompact(CompactResult),
    /// The recent samples of the `metrics` topic, oldest first.
    Metrics(Vec<MetricsSample>),
    Update(Box<UpdateState>),
}

/// What the running engine reports about itself, without a Docker API request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineVersions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containerd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    pub version: String,
    pub protocol_version: ProtocolVersion,
}

impl VersionInfo {
    pub fn current() -> Self {
        Self {
            version: wisp_core::VERSION.to_owned(),
            protocol_version: PROTOCOL_VERSION,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    EngineState,
    Log,
    Oom,
    ShowGui,
    Metrics,
    Update,
    Quit,
}

impl Topic {
    /// The protocol version that added the topic; an older wispd rejects it.
    pub fn since(self) -> ProtocolVersion {
        let minor = match self {
            Self::EngineState | Self::Log => 0,
            Self::Oom => 1,
            Self::ShowGui => 2,
            Self::Metrics => 3,
            Self::Update => 7,
            Self::Quit => 11,
        };
        ProtocolVersion { major: 1, minor }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "topic", content = "payload", rename_all = "snake_case")]
pub enum Event {
    EngineState(EngineState),
    Log(LogLine),
    /// The kernel killed a process in the engine for going over `resources.memory_max`.
    Oom(OomEvent),
    ShowGui(ShowGui),
    /// Collected every 2 s while at least one client subscribes (GH-41).
    Metrics(Box<MetricsSample>),
    Update(Box<UpdateState>),
    /// The user quit Wisp from the tray: wispd is about to exit, and the app closes too (GH-288).
    Quit,
}

impl Event {
    pub fn topic(&self) -> Topic {
        match self {
            Self::EngineState(_) => Topic::EngineState,
            Self::Log(_) => Topic::Log,
            Self::Oom(_) => Topic::Oom,
            Self::ShowGui(_) => Topic::ShowGui,
            Self::Metrics(_) => Topic::Metrics,
            Self::Update(_) => Topic::Update,
            Self::Quit => Topic::Quit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message} ({code})")]
pub struct ErrorPayload {
    pub code: ErrorCode,
    pub message: String,
}

impl ErrorPayload {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn from_error<E: HasErrorCode + fmt::Display>(error: &E) -> Self {
        Self::new(error.code(), error.to_string())
    }
}

impl HasErrorCode for ErrorPayload {
    fn code(&self) -> ErrorCode {
        self.code
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rejection {
    pub id: Option<RequestId>,
    pub error: ErrorPayload,
}

/// Methods whose params were added in a minor version; a request without them gets `{}`.
const OPTIONAL_PARAMS: &[&str] = &["show_gui"];

fn default_optional_params(value: &mut Value) {
    if let Some(method) = value.get_mut("method").and_then(Value::as_object_mut)
        && method
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| OPTIONAL_PARAMS.contains(&name))
    {
        method
            .entry("params")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
    }
}

pub fn decode_client_message(frame: &[u8]) -> Result<ClientMessage, Rejection> {
    let mut value = parse_frame(frame)?;
    default_optional_params(&mut value);
    let message = ClientMessage::deserialize(&value).map_err(|e| classify_rejection(&value, &e))?;
    if let ClientMessage::Request {
        id,
        method: method @ (Method::SetConfig(_) | Method::SetConfigWithTelemetry(_)),
    } = &message
    {
        reject_unknown_config_fields(*id, method.name(), &value)?;
        if matches!(method, Method::SetConfigWithTelemetry(_))
            && value
                .pointer("/method/params/general/telemetry")
                .and_then(Value::as_bool)
                .is_none()
        {
            return Err(Rejection {
                id: Some(*id),
                error: ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    "general.telemetry must be explicit",
                ),
            });
        }
    }
    Ok(message)
}

pub fn decode_server_message(frame: &[u8]) -> Result<ServerMessage, Rejection> {
    let value = parse_frame(frame)?;
    ServerMessage::deserialize(&value).map_err(|e| {
        let kind = value.get("type").and_then(Value::as_str);
        Rejection {
            id: match kind {
                Some("response") => value.get("id").and_then(Value::as_u64),
                _ => None,
            },
            error: ErrorPayload::new(
                ErrorCode::IpcProtocol,
                format!(
                    "cannot decode a `{}` message: {e}",
                    kind.unwrap_or("untyped"),
                ),
            ),
        }
    })
}

fn parse_frame(frame: &[u8]) -> Result<Value, Rejection> {
    serde_json::from_slice(frame).map_err(|e| Rejection {
        id: None,
        error: ErrorPayload::new(
            ErrorCode::IpcProtocol,
            format!("frame is not valid JSON: {e}"),
        ),
    })
}

fn reject_unknown_config_fields(
    id: RequestId,
    method: &str,
    value: &Value,
) -> Result<(), Rejection> {
    let Some(params) = value.pointer("/method/params") else {
        return Ok(());
    };
    let mut unknown = Vec::new();
    let _: Result<Config, _> =
        serde_ignored::deserialize(params, |path| unknown.push(path.to_string()));
    if unknown.is_empty() {
        return Ok(());
    }
    Err(Rejection {
        id: Some(id),
        error: ErrorPayload::new(
            ErrorCode::InvalidArgument,
            format!(
                "invalid parameters for method `{method}`: unknown fields {}",
                unknown.join(", "),
            ),
        ),
    })
}

fn classify_rejection(value: &Value, error: &serde_json::Error) -> Rejection {
    let id = value.get("id").and_then(Value::as_u64);
    let error = match value.get("type").and_then(Value::as_str) {
        Some("request") => {
            let name = value
                .get("method")
                .and_then(|m| m.get("name"))
                .and_then(Value::as_str);
            match name {
                Some(name) if Method::NAMES.contains(&name) => ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid parameters for method `{name}`: {error}"),
                ),
                Some(name) => {
                    ErrorPayload::new(ErrorCode::UnknownMethod, format!("unknown method `{name}`"))
                }
                None => ErrorPayload::new(
                    ErrorCode::IpcProtocol,
                    format!("request without a method name: {error}"),
                ),
            }
        }
        Some("subscribe" | "unsubscribe") => ErrorPayload::new(
            ErrorCode::InvalidArgument,
            format!("invalid topic: {error}"),
        ),
        _ => ErrorPayload::new(ErrorCode::IpcProtocol, format!("invalid message: {error}")),
    };
    Rejection { id, error }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn all_methods() -> Vec<Method> {
        vec![
            Method::GetState,
            Method::StartEngine,
            Method::StopEngine,
            Method::RestartEngine,
            Method::ResetEngine("RESET WISP".to_owned()),
            Method::PurgeEngine("PURGE WISP".to_owned()),
            Method::GetConfig,
            Method::SetConfig(Box::default()),
            Method::SetConfigWithTelemetry(Box::default()),
            Method::GetVersion,
            Method::GetEngineVersions,
            Method::Shutdown,
            Method::ShowGui(ShowGui::page(GuiPage::Troubleshoot)),
            Method::GetStats,
            Method::FastTask(wisp_agent_proto::task::TaskRequest::Prune {}),
            Method::DiskUsage,
            Method::DiskTrim,
            Method::DiskCompact(None),
            Method::GetMetrics,
            Method::GetUpdate,
            Method::CheckUpdate,
            Method::InstallUpdate(InstallUpdate {
                version: "0.2.0".to_owned(),
                stop_containers: true,
            }),
            Method::DowngradeUpdate(DowngradeUpdate {
                version: "0.1.0".to_owned(),
            }),
        ]
    }

    #[test]
    fn release_review_covers_every_control_method() {
        let review = include_str!("../../../docs/security.md");
        let table = review.split_once("| Methods | Check |").unwrap().1;
        let methods: Vec<_> = table
            .lines()
            .skip(2)
            .map(str::trim_start)
            .take_while(|line| line.starts_with('|'))
            .filter_map(|line| line.split('|').nth(1))
            .filter(|cell| cell.trim_start().starts_with('`'))
            .flat_map(|cell| cell.split(','))
            .map(|name| name.trim().trim_matches('`'))
            .collect();
        for name in Method::NAMES {
            assert!(methods.contains(name), "missing release check for {name}");
        }
    }

    #[test]
    fn method_names_match_wire_names() {
        let methods = all_methods();
        assert_eq!(methods.len(), Method::NAMES.len());
        for method in methods {
            let json = serde_json::to_value(&method).unwrap();
            assert_eq!(json["name"], method.name());
            assert!(Method::NAMES.contains(&method.name()));
            assert_eq!(serde_json::from_value::<Method>(json).unwrap(), method);
        }
    }

    #[test]
    fn request_wire_format() {
        let message = ClientMessage::Request {
            id: 3,
            method: Method::GetState,
        };
        assert_eq!(
            serde_json::to_value(&message).unwrap(),
            json!({ "type": "request", "id": 3, "method": { "name": "get_state" } }),
        );
    }

    #[test]
    fn response_wire_format() {
        let ok = ServerMessage::Response(Response {
            id: 4,
            outcome: Outcome::Result(Reply::State(EngineState::Stopped)),
        });
        let json = serde_json::to_value(&ok).unwrap();
        assert_eq!(
            json,
            json!({ "type": "response", "id": 4, "result": { "state": { "status": "stopped" } } }),
        );
        assert_eq!(serde_json::from_value::<ServerMessage>(json).unwrap(), ok);

        let err = ServerMessage::Response(Response {
            id: 5,
            outcome: Outcome::Error(ErrorPayload::new(ErrorCode::EngineBusy, "busy")),
        });
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(
            json,
            json!({
                "type": "response",
                "id": 5,
                "error": { "code": "engine_busy", "message": "busy" },
            }),
        );
        assert_eq!(serde_json::from_value::<ServerMessage>(json).unwrap(), err);
    }

    #[test]
    fn event_wire_format() {
        let event = ServerMessage::Event(Event::EngineState(EngineState::Running));
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json,
            json!({ "type": "event", "topic": "engine_state", "payload": { "status": "running" } }),
        );
        assert_eq!(
            serde_json::from_value::<ServerMessage>(json).unwrap(),
            event,
        );
    }

    #[test]
    fn every_message_round_trips() {
        let config = Box::new(Config::default());
        let client = [
            ClientMessage::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                client: PeerInfo::new("test"),
            }),
            ClientMessage::Request {
                id: 1,
                method: Method::SetConfig(config.clone()),
            },
            ClientMessage::Subscribe {
                id: 2,
                topic: Topic::Log,
            },
            ClientMessage::Unsubscribe {
                id: 3,
                topic: Topic::EngineState,
            },
        ];
        for message in client {
            let bytes = serde_json::to_vec(&message).unwrap();
            assert_eq!(decode_client_message(&bytes).unwrap(), message);
        }
        let server = [
            ServerMessage::HelloAck(HelloAck {
                protocol_version: PROTOCOL_VERSION,
                server: PeerInfo::new("wispd"),
            }),
            ServerMessage::Response(Response {
                id: 1,
                outcome: Outcome::Result(Reply::Config(config)),
            }),
            ServerMessage::Response(Response {
                id: 2,
                outcome: Outcome::Result(Reply::Version(VersionInfo::current())),
            }),
            ServerMessage::Response(Response {
                id: 3,
                outcome: Outcome::Result(Reply::Stats(Box::new(EngineStats {
                    memory_current: 1 << 30,
                    memory_max: Some(2 << 30),
                    memory_file: 1 << 29,
                    vm_memory: Some(8 << 30),
                    oom_kills: 1,
                    cpu_usage_usec: 10,
                    cpu_throttled_usec: 2,
                    last_reclaim: None,
                    lazy_start: Some(wisp_core::state::LazyStart {
                        at: 1_765_459_200,
                        client: wisp_core::state::ApiClient {
                            pid: Some(4321),
                            exe: Some("docker.exe".to_owned()),
                            parent: Some("pwsh.exe".to_owned()),
                        },
                        request: "GET /containers/json".to_owned(),
                    }),
                }))),
            }),
            ServerMessage::Event(Event::Oom(OomEvent {
                kills: 1,
                total: 2,
                memory_max: Some(512 << 20),
                scope: wisp_core::resources::OomScope::Container,
            })),
            ServerMessage::Response(Response {
                id: 4,
                outcome: Outcome::Result(Reply::EngineVersions(Some(EngineVersions {
                    transport: Some("stdio".to_owned()),
                    agent: "0.1.0".to_owned(),
                    dockerd: Some("29.1.3".to_owned()),
                    containerd: None,
                }))),
            }),
            ServerMessage::Response(Response {
                id: 5,
                outcome: Outcome::Result(Reply::EngineVersions(None)),
            }),
            ServerMessage::Response(Response {
                id: 6,
                outcome: Outcome::Result(Reply::Disk(Box::default())),
            }),
            ServerMessage::Response(Response {
                id: 7,
                outcome: Outcome::Result(Reply::DiskTrim(TrimResult {
                    discarded_bytes: 1 << 40,
                    elapsed_ms: 700,
                    allocated_before: 3 << 30,
                    allocated_after: 1 << 30,
                })),
            }),
            ServerMessage::Response(Response {
                id: 8,
                outcome: Outcome::Result(Reply::DiskCompact(CompactResult {
                    method: wisp_core::disk::CompactMethod::WslCompact,
                    allocated_before: 3 << 30,
                    allocated_after: 1 << 30,
                    sparse: true,
                })),
            }),
            ServerMessage::Response(Response {
                id: 9,
                outcome: Outcome::Result(Reply::Metrics(vec![MetricsSample::default()])),
            }),
            ServerMessage::Event(Event::Metrics(Box::default())),
            ServerMessage::Event(Event::Log(LogLine {
                level: LogLevel::Warn,
                target: "wispd".to_owned(),
                message: "hello".to_owned(),
            })),
            ServerMessage::Error {
                error: ErrorPayload::new(ErrorCode::IpcProtocol, "bad"),
            },
        ];
        for message in server {
            let json = serde_json::to_string(&message).unwrap();
            assert_eq!(
                serde_json::from_str::<ServerMessage>(&json).unwrap(),
                message,
            );
        }
    }

    #[test]
    fn stats_carry_the_lazy_start_only_when_there_is_one() {
        let older = br#"{"type":"response","id":1,"result":{"stats":{"memory_current":1,
            "memory_file":0,"oom_kills":0,"cpu_usage_usec":0,"cpu_throttled_usec":0}}}"#;
        let ServerMessage::Response(Response {
            outcome: Outcome::Result(Reply::Stats(stats)),
            ..
        }) = decode_server_message(older).unwrap()
        else {
            panic!("not stats");
        };
        assert_eq!(stats.lazy_start, None);
        let json = serde_json::to_value(Reply::Stats(stats.clone())).unwrap();
        assert!(json["stats"].get("lazy_start").is_none(), "{json}");
        let started = br#"{"type":"response","id":1,"result":{"stats":{"memory_current":1,
            "memory_file":0,"oom_kills":0,"cpu_usage_usec":0,"cpu_throttled_usec":0,
            "lazy_start":{"at":5,"client":{"pid":9,"exe":"Code.exe"},"request":"GET /info"}}}}"#;
        let ServerMessage::Response(Response {
            outcome: Outcome::Result(Reply::Stats(stats)),
            ..
        }) = decode_server_message(started).unwrap()
        else {
            panic!("not stats");
        };
        let start = stats.lazy_start.unwrap();
        assert_eq!(start.to_string(), "started by Code.exe: GET /info");
        assert_eq!(start.client.pid, Some(9));
    }

    #[test]
    fn unknown_method_is_rejected_with_its_id() {
        let frame = br#"{"type":"request","id":7,"method":{"name":"frobnicate"}}"#;
        let rejection = decode_client_message(frame).unwrap_err();
        assert_eq!(rejection.id, Some(7));
        assert_eq!(rejection.error.code, ErrorCode::UnknownMethod);
        assert!(rejection.error.message.contains("frobnicate"));
    }

    #[test]
    fn bad_params_are_invalid_argument() {
        let frame =
            br#"{"type":"request","id":8,"method":{"name":"set_config","params":{"bogus":1}}}"#;
        let rejection = decode_client_message(frame).unwrap_err();
        assert_eq!(rejection.id, Some(8));
        assert_eq!(rejection.error.code, ErrorCode::InvalidArgument);
        assert!(rejection.error.message.contains("bogus"));

        let frame = br#"{"type":"request","id":9,"method":{"name":"set_config","params":{"engine":{"turbo":true}}}}"#;
        let rejection = decode_client_message(frame).unwrap_err();
        assert_eq!(rejection.id, Some(9));
        assert!(rejection.error.message.contains("engine.turbo"));
    }

    #[test]
    fn telemetry_writes_require_an_explicit_boolean() {
        for params in [r#"{}"#, r#"{"general":{"telemetry":false,"extra":1}}"#] {
            let frame = format!(
                r#"{{"type":"request","id":9,"method":{{"name":"set_config_with_telemetry","params":{params}}}}}"#,
            );
            assert_eq!(
                decode_client_message(frame.as_bytes())
                    .unwrap_err()
                    .error
                    .code,
                ErrorCode::InvalidArgument,
            );
        }
    }

    #[test]
    fn config_reply_with_unknown_fields_decodes() {
        let frame =
            br#"{"type":"response","id":3,"result":{"config":{"engine":{"turbo":true},"gpu":{}}}}"#;
        let message = decode_server_message(frame).unwrap();
        assert_eq!(
            message,
            ServerMessage::Response(Response {
                id: 3,
                outcome: Outcome::Result(Reply::Config(Box::default())),
            }),
        );
    }

    #[test]
    fn undecodable_response_keeps_its_id() {
        let frame = br#"{"type":"response","id":1,"result":{"state":{"status":"paused"}}}"#;
        let rejection = decode_server_message(frame).unwrap_err();
        assert_eq!(rejection.id, Some(1));
        assert_eq!(rejection.error.code, ErrorCode::IpcProtocol);

        let frame = br#"{"type":"event","id":1,"topic":"weather","payload":{}}"#;
        assert_eq!(decode_server_message(frame).unwrap_err().id, None);
        assert_eq!(decode_server_message(b"{").unwrap_err().id, None);
    }

    #[test]
    fn unknown_topic_is_invalid_argument() {
        let frame = br#"{"type":"subscribe","id":9,"topic":"weather"}"#;
        let rejection = decode_client_message(frame).unwrap_err();
        assert_eq!(rejection.id, Some(9));
        assert_eq!(rejection.error.code, ErrorCode::InvalidArgument);
    }

    #[test]
    fn garbage_is_a_protocol_error() {
        let rejection = decode_client_message(b"not json").unwrap_err();
        assert_eq!(rejection.id, None);
        assert_eq!(rejection.error.code, ErrorCode::IpcProtocol);

        let rejection = decode_client_message(br#"{"type":"dance"}"#).unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::IpcProtocol);
    }

    #[test]
    fn show_gui_without_params_still_decodes() {
        let frame = br#"{"type":"request","id":1,"method":{"name":"show_gui"}}"#;
        assert_eq!(
            decode_client_message(frame).unwrap(),
            ClientMessage::Request {
                id: 1,
                method: Method::ShowGui(ShowGui::default()),
            },
        );
        let frame =
            br#"{"type":"request","id":2,"method":{"name":"show_gui","params":{"page":"troubleshoot"}}}"#;
        assert_eq!(
            decode_client_message(frame).unwrap(),
            ClientMessage::Request {
                id: 2,
                method: Method::ShowGui(ShowGui::page(GuiPage::Troubleshoot)),
            },
        );
        let frame =
            br#"{"type":"request","id":3,"method":{"name":"show_gui","params":{"page":"spa"}}}"#;
        assert_eq!(
            decode_client_message(frame).unwrap_err().error.code,
            ErrorCode::InvalidArgument,
        );
    }

    #[test]
    fn quit_event_wire_format() {
        let event = ServerMessage::Event(Event::Quit);
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json, json!({ "type": "event", "topic": "quit" }));
        assert_eq!(
            serde_json::from_value::<ServerMessage>(json).unwrap(),
            event,
        );
    }

    #[test]
    fn show_gui_event_wire_format() {
        let event = ServerMessage::Event(Event::ShowGui(ShowGui::page(GuiPage::Settings)));
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json,
            json!({ "type": "event", "topic": "show_gui", "payload": { "page": "settings" } }),
        );
        assert_eq!(
            serde_json::from_value::<ServerMessage>(json).unwrap(),
            event,
        );
    }

    #[test]
    fn gui_pages_parse_from_their_names() {
        for page in GuiPage::ALL {
            assert_eq!(page.as_str().parse::<GuiPage>().unwrap(), page);
            assert_eq!(serde_json::to_value(page).unwrap(), json!(page.as_str()),);
        }
        assert!("gallery".parse::<GuiPage>().is_err());
    }

    #[test]
    fn the_newest_feature_is_as_new_as_the_protocol() {
        assert_eq!(FAST_TASK_PEER_VERSION, PROTOCOL_VERSION);
        assert!(FAST_TASK_VERSION < FAST_TASK_PEER_VERSION);
        assert!(QUIT_VERSION < FAST_TASK_VERSION);
        assert_eq!(Topic::Quit.since(), QUIT_VERSION);
        assert!(REBOOT_NOTICE_VERSION < TELEMETRY_VERSION);
        assert!(LAZY_START_VERSION < REBOOT_NOTICE_VERSION);
        assert!(UPDATE_VERSION < LAZY_START_VERSION);
        assert_eq!(Topic::Update.since(), UPDATE_VERSION);
        assert_eq!(
            Topic::Metrics.since(),
            ProtocolVersion { major: 1, minor: 3 },
        );
        assert!(Topic::Metrics.since() < COMPACT_PARAMS_VERSION);
        assert!(COMPACT_PARAMS_VERSION < UPDATE_VERSION);
        assert!(Topic::Oom.since() < Topic::ShowGui.since());
    }

    #[test]
    fn update_wire_format() {
        use crate::update::{RollbackOffer, UpdateOffer, UpdatePhase};

        let available = UpdateState {
            current: "0.1.0".to_owned(),
            checked_at: Some(1_765_459_200),
            reboot_required: None,
            phase: UpdatePhase::Available(UpdateOffer {
                version: "0.2.0".to_owned(),
                notes: String::new(),
                size: 7,
                min_distro_version: "0.1.0".to_owned(),
            }),
        };
        let event = ServerMessage::Event(Event::Update(Box::new(available.clone())));
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json,
            json!({
                "type": "event",
                "topic": "update",
                "payload": {
                    "current": "0.1.0",
                    "checked_at": 1_765_459_200,
                    "phase": {
                        "status": "available",
                        "version": "0.2.0",
                        "size": 7,
                        "min_distro_version": "0.1.0",
                    },
                },
            }),
        );
        assert_eq!(
            serde_json::from_value::<ServerMessage>(json).unwrap(),
            event,
        );

        let rollback = ServerMessage::Response(Response {
            id: 3,
            outcome: Outcome::Result(Reply::Update(Box::new(UpdateState {
                current: "0.2.0".to_owned(),
                checked_at: None,
                reboot_required: Some("0.2.0".to_owned()),
                phase: UpdatePhase::RollbackOffered(RollbackOffer {
                    version: "0.1.0".to_owned(),
                    message: "dockerd did not answer".to_owned(),
                }),
            }))),
        });
        let json = serde_json::to_string(&rollback).unwrap();
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            rollback,
        );

        let frame = br#"{"type":"request","id":4,"method":{"name":"install_update","params":{"version":"0.2.0"}}}"#;
        assert_eq!(
            decode_client_message(frame).unwrap(),
            ClientMessage::Request {
                id: 4,
                method: Method::InstallUpdate(InstallUpdate {
                    version: "0.2.0".to_owned(),
                    stop_containers: false,
                }),
            },
        );
    }

    /// A 1.2 or 1.3 wispd knows `disk_compact` without params and rejects `{}`, so default
    /// params must go out as none.
    #[test]
    fn disk_compact_without_params_keeps_the_old_wire_format() {
        let encoded = |method: Method| {
            serde_json::to_value(ClientMessage::Request { id: 1, method }).unwrap()["method"]
                .clone()
        };
        assert_eq!(
            encoded(Method::DiskCompact(None)),
            json!({"name": "disk_compact", "params": null}),
        );
        assert_eq!(
            encoded(Method::DiskCompact(Some(CompactParams {
                running_engine: wisp_core::disk::RunningEngine::Keep,
            }))),
            json!({"name": "disk_compact", "params": {"running_engine": "keep"}}),
        );
        for frame in [
            &br#"{"type":"request","id":1,"method":{"name":"disk_compact"}}"#[..],
            br#"{"type":"request","id":1,"method":{"name":"disk_compact","params":null}}"#,
        ] {
            assert!(matches!(
                decode_client_message(frame).unwrap(),
                ClientMessage::Request {
                    method: Method::DiskCompact(None),
                    ..
                },
            ));
        }
    }

    #[test]
    fn major_version_decides_compatibility() {
        let v1_0 = ProtocolVersion { major: 1, minor: 0 };
        let v1_4 = ProtocolVersion { major: 1, minor: 4 };
        let v2_0 = ProtocolVersion { major: 2, minor: 0 };
        assert!(v1_0.is_compatible_with(v1_4));
        assert!(!v1_4.is_compatible_with(v2_0));
        assert_eq!(v1_4.to_string(), "1.4");
    }
}
